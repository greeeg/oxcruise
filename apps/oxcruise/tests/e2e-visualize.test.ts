import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, test } from "vitest";
import { OxcruiseError, visualize } from "../src-js/cruise.ts";
import { initGitRepo, project } from "./helpers.ts";

function parseVizData(html: string): Record<string, unknown> {
  const match = html.match(/globalThis\.OXCRUISE_DATA = JSON\.parse\('([^']+)'\);<\/script>/);
  expect(match).not.toBeNull();
  const unescaped = match![1]!
    .replace(/\\u003c/g, "<")
    .replace(/\\'/g, "'")
    .replace(/\\\\/g, "\\");
  return JSON.parse(unescaped) as Record<string, unknown>;
}

describe("visualize() programmatic API", () => {
  test("writes a single-file HTML report with custom outFile, in-memory config, and symbols", async () => {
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
    const data = parseVizData(readFileSync(res.outFile, "utf8"));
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
    initGitRepo(dir);

    writeFileSync(join(dir, "src/leaf.ts"), "export const x = 2;\n");
    writeFileSync(join(dir, "src/added.ts"), "export const y = 3;\n");

    const res = await visualize({
      cwd: dir,
      entries: ["src"],
      outFile: "pr-diff.html",
      diff: "HEAD",
    });
    const data = parseVizData(readFileSync(res.outFile, "utf8")) as {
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
});
