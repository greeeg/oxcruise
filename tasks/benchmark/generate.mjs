// Deterministic synthetic repositories for benchmarking.
//
//   node generate.mjs <dir> <modules> [--ts] [--unused] [--realistic] [--node-modules] [--monorepo]
//
// Default mode: modules are spread over folders; each imports ~6 others (mostly lower-numbered, so
// the graph is nearly a DAG like real code), a few import type-only, a few lazily, and a handful
// form cycles. `.js` ESM is readable by dependency-cruiser without extra parsers; `--ts` writes
// TypeScript.
//
// `--unused` mode (intended with `--ts`): generates a realistic dead-code TypeScript repository
// with an explicit `src/index.ts` entry point, `tsconfig.json`, `package.json` (used + unused
// dependencies/devDependencies and `scripts`), value/type/enum exports, barrel re-exports, ~10%
// unused exports, ~5% unreachable modules, and `*.test.ts` files for `--production` comparisons.

import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";

const [dir, countArg, ...flags] = process.argv.slice(2);
if (!dir || !countArg) {
  console.error("usage: node generate.mjs <dir> <modules> [--ts] [--unused]");
  process.exit(2);
}
const count = Number(countArg);
const isTs = flags.includes("--ts");
const unusedMode = flags.includes("--unused");
const realisticMode = flags.includes("--realistic");
const nodeModulesMode = flags.includes("--node-modules");
const monorepoMode = flags.includes("--monorepo");
const ext = isTs || unusedMode || monorepoMode ? "ts" : "js";

// mulberry32: small, fast, seedable
let seed = 0x9e3779b9;
const rand = () => {
  seed |= 0;
  seed = (seed + 0x6d2b79f5) | 0;
  let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
  t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
  return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
};

function relative(from, to) {
  const a = from.split("/");
  const b = to.split("/");
  let i = 0;
  while (i < a.length && i < b.length - 1 && a[i] === b[i]) i++;
  return [...a.slice(i).map(() => ".."), ...b.slice(i)].join("/");
}

function realisticBody(i) {
  if (!realisticMode) return "";
  return `
/**
 * Computes normalized state payload for module ${i}.
 * @param input - raw records to aggregate
 * @returns summarized metrics and lookup table
 */
export interface Record${i} {
  readonly id: string;
  readonly weight: number;
  readonly tags: readonly string[];
  readonly metadata?: { source: string; version: number };
}

function normalizeTag${i}(raw: string): string {
  const trimmed = raw.trim().toLowerCase();
  return trimmed.length > 0 ? trimmed.replace(/[^a-z0-9_-]+/g, "-") : "default";
}

export function summarize${i}(items: readonly Record${i}[]): { total: number; index: Record<string, number> } {
  const index: Record<string, number> = {};
  let total = 0;
  for (let idx = 0; idx < items.length; idx++) {
    const item = items[idx]!;
    const weight = Number.isFinite(item.weight) ? item.weight : 0;
    total += weight;
    for (const tag of item.tags) {
      const key = normalizeTag${i}(tag);
      index[key] = (index[key] ?? 0) + weight;
    }
  }
  return { total, index };
}

export function formatSummary${i}(items: readonly Record${i}[]): string {
  const { total, index } = summarize${i}(items);
  const keys = Object.keys(index).sort();
  return keys.map((k) => \`\${k}=\${index[k]}\`).join(", ") + \` (total=\${total})\`;
}

export class Store${i} {
  private readonly items: Record${i}[] = [];
  add(record: Record${i}): number {
    this.items.push(record);
    return this.items.length;
  }
  snapshot(): string {
    return formatSummary${i}(this.items);
  }
}
`;
}

function writeFakeNodeModules(rootDir) {
  if (!nodeModulesMode) return;
  const pkgs = [
    { name: "lodash", version: "4.17.21" },
    { name: "react", version: "19.0.0" },
    { name: "zod", version: "3.24.0" },
    { name: "@acme/utils", version: "1.2.0" },
    { name: "legacy-pkg", version: "0.9.0", deprecated: "Use @acme/utils instead" },
  ];
  for (const pkg of pkgs) {
    const pkgDir = join(rootDir, "node_modules", pkg.name);
    mkdirSync(pkgDir, { recursive: true });
    const manifest = {
      name: pkg.name,
      version: pkg.version,
      main: "./index.js",
      ...(pkg.deprecated ? { deprecated: pkg.deprecated } : {}),
    };
    writeFileSync(join(pkgDir, "package.json"), JSON.stringify(manifest, null, 2) + "\n");
    writeFileSync(
      join(pkgDir, "index.js"),
      `export default "${pkg.name}";\nexport const version = "${pkg.version}";\n`,
    );
  }
}

if (monorepoMode) {
  generateMonorepo();
} else if (unusedMode) {
  generateUnusedRepo();
} else {
  generateGraphRepo();
}

function generateGraphRepo() {
  const perFolder = 25;
  const folders = Math.ceil(count / perFolder);
  const path = (i) =>
    `pkg${Math.floor(i / (perFolder * 20))}/feature${Math.floor(i / perFolder) % 20}/m${i}.${ext}`;

  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  writeFileSync(
    join(dir, "package.json"),
    JSON.stringify({ name: "synthetic", private: true, dependencies: { lodash: "4" } }),
  );

  for (let i = 0; i < count; i++) {
    const lines = [];
    const imports = 4 + Math.floor(rand() * 5);
    const seen = new Set();
    for (let k = 0; k < imports; k++) {
      // Like real code: imports mostly point "down" to lower-numbered modules (80% nearby, 20% anywhere
      // below), and about 1 in 200 points back "up", which closes a cycle.
      const down = rand() < 0.8 ? i - 1 - Math.floor(rand() * 40) : Math.floor(rand() * i);
      const up = i + 1 + Math.floor(rand() * 40);
      const target = Math.max(0, Math.min(count - 1, rand() < 0.005 ? up : down));
      if (target === i || seen.has(target)) continue;
      seen.add(target);
      let rel = relative(dirname(path(i)), path(target)).replace(/\.ts$/, "");
      if (!rel.startsWith(".")) rel = `./${rel}`;
      const r = rand();
      if (r < 0.1 && ext === "ts") lines.push(`import type { v${target} } from "${rel}";`);
      else if (r < 0.15) lines.push(`const lazy${target} = () => import("${rel}");`);
      else lines.push(`import { v${target} } from "${rel}";`);
    }
    if (i % 7 === 0) lines.push('import fs from "node:fs";');
    if (i % 11 === 0) lines.push('import _ from "lodash";');
    lines.push(`export const v${i} = ${i};`);
    const body = realisticBody(i);
    if (body) lines.push(body);
    const file = join(dir, path(i));
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, lines.join("\n") + "\n");
  }
  writeFakeNodeModules(dir);
  console.log(`${count} modules in ${folders} folders -> ${dir}`);
}

function generateUnusedRepo() {
  const perFolder = 25;
  const deadCount = Math.max(1, Math.floor(count * 0.05));
  const testCount = Math.max(1, Math.floor(count * 0.05));
  const liveCount = Math.max(1, count - deadCount - testCount);
  const folderOf = (i) =>
    `src/pkg${Math.floor(i / (perFolder * 20))}/feature${Math.floor(i / perFolder) % 20}`;
  const modPath = (i) => `${folderOf(i)}/m${i}.ts`;

  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  writeFileSync(
    join(dir, "package.json"),
    JSON.stringify(
      {
        name: "synthetic-unused",
        private: true,
        main: "src/index.ts",
        scripts: {
          build: "tsc --noEmit",
        },
        dependencies: {
          lodash: "4.17.21",
          "unused-prod-pkg": "1.0.0",
        },
        devDependencies: {
          typescript: "5.8.0",
          vitest: "3.0.0",
          "unused-dev-pkg": "1.0.0",
        },
      },
      null,
      2,
    ) + "\n",
  );
  writeFileSync(
    join(dir, "tsconfig.json"),
    JSON.stringify(
      {
        compilerOptions: {
          target: "ES2022",
          module: "ESNext",
          moduleResolution: "Bundler",
          strict: true,
          noEmit: true,
        },
        include: ["src"],
      },
      null,
      2,
    ) + "\n",
  );

  // Track which folders exist so each folder can have a barrel (`index.ts`) re-exporting its live modules.
  const folderMembers = new Map();
  for (let i = 0; i < liveCount; i++) {
    const f = folderOf(i);
    if (!folderMembers.has(f)) folderMembers.set(f, []);
    folderMembers.get(f).push(i);
  }

  // Generate live modules (0 .. liveCount - 1)
  for (let i = 0; i < liveCount; i++) {
    const lines = [];
    const refs = [];
    const imports = 3 + Math.floor(rand() * 4);
    const seen = new Set();
    for (let k = 0; k < imports; k++) {
      const target =
        rand() < 0.8 ? i - 1 - Math.floor(rand() * 30) : Math.floor(rand() * Math.max(1, i));
      if (target < 0 || target >= i || seen.has(target)) continue;
      seen.add(target);
      let rel = relative(dirname(modPath(i)), modPath(target)).replace(/\.ts$/, "");
      if (!rel.startsWith(".")) rel = `./${rel}`;
      if (target % 5 === 0) {
        lines.push(`import { v${target}, E${target} } from "${rel}";`);
        refs.push(`v${target}`, `E${target}.Used`);
      } else if (rand() < 0.25) {
        lines.push(`import type { T${target} } from "${rel}";`);
        lines.push(`type LocalT${target} = T${target};`);
      } else {
        lines.push(`import { v${target} } from "${rel}";`);
        refs.push(`v${target}`);
      }
    }
    if (i % 13 === 0) {
      lines.push('import _ from "lodash";');
      refs.push("Boolean(_)");
    }
    lines.push(`export type T${i} = { id: number };`);
    lines.push(`export const v${i} = [${refs.join(", ")}].length + ${i};`);
    if (i % 5 === 0) {
      lines.push(`export enum E${i} { Used = 1, Unused = 2 }`);
    }
    // ~10% intentionally unused exports (never imported anywhere)
    if (i % 10 === 0) {
      lines.push(`export const deadExport${i} = ${i};`);
    }
    // Export used only by a test file (caught in --production mode)
    if (i < testCount) {
      lines.push(`export const testOnly${i} = ${i};`);
    }
    const body = realisticBody(i);
    if (body) lines.push(body);
    const file = join(dir, modPath(i));
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, lines.join("\n") + "\n");
  }

  // Generate folder barrels and `src/index.ts` entry point so all live modules are reachable
  const barrelImports = [];
  const barrelRefs = [];
  let bIdx = 0;
  for (const [folder, members] of folderMembers.entries()) {
    const barrelLines = [];
    const picked = [];
    for (const m of members) {
      if (m % 4 === 0) {
        barrelLines.push(`export * from "./m${m}";`);
      } else {
        barrelLines.push(`export { v${m} } from "./m${m}";`);
      }
      picked.push(`v${m}`);
    }
    writeFileSync(join(dir, folder, "index.ts"), barrelLines.join("\n") + "\n");
    const relFromSrc = `./${folder.slice("src/".length)}/index`;
    const sample = picked.slice(0, 6);
    barrelImports.push(`import { ${sample.join(", ")} } from "${relFromSrc}";`);
    barrelRefs.push(...sample);
    bIdx++;
  }
  writeFileSync(
    join(dir, "src/index.ts"),
    [...barrelImports, `export const boot = [${barrelRefs.join(", ")}].length;`].join("\n") + "\n",
  );

  // Generate ~5% unreachable/dead modules
  for (let d = 0; d < deadCount; d++) {
    const idx = liveCount + d;
    const file = join(dir, `src/dead/orphan${d}.ts`);
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, `export const orphan${idx} = ${idx};\n`);
  }

  // Generate ~5% test modules importing `testOnly{t}` from live modules
  for (let t = 0; t < testCount; t++) {
    const targetPath = modPath(t);
    let rel = relative("src/tests", targetPath).replace(/\.ts$/, "");
    if (!rel.startsWith(".")) rel = `./${rel}`;
    const file = join(dir, `src/tests/t${t}.test.ts`);
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, `import { testOnly${t} } from "${rel}";\nconsole.log(testOnly${t});\n`);
  }

  writeFakeNodeModules(dir);
  console.log(
    `${count} modules (${liveCount} live, ${deadCount} dead, ${testCount} tests, ${bIdx} barrels) -> ${dir}`,
  );
}

function generateMonorepo() {
  const pkgCount = Math.max(4, Math.min(50, Math.round(count / 50)));
  const perPkg = Math.max(1, Math.floor(count / pkgCount));
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  writeFileSync(
    join(dir, "package.json"),
    JSON.stringify(
      {
        name: "synthetic-monorepo",
        private: true,
        workspaces: ["packages/*"],
        devDependencies: { typescript: "5.8.0" },
      },
      null,
      2,
    ) + "\n",
  );
  writeFakeNodeModules(dir);

  let total = 0;
  for (let p = 0; p < pkgCount; p++) {
    const pkgName = `@repo/pkg-${String(p).padStart(2, "0")}`;
    const pkgDir = join(dir, "packages", `pkg-${String(p).padStart(2, "0")}`);
    mkdirSync(join(pkgDir, "src"), { recursive: true });
    const deps = { lodash: "4.17.21" };
    if (p > 0) deps[`@repo/pkg-${String(p - 1).padStart(2, "0")}`] = "workspace:*";
    if (p > 2) deps[`@repo/pkg-${String(Math.floor(p / 2)).padStart(2, "0")}`] = "workspace:*";
    writeFileSync(
      join(pkgDir, "package.json"),
      JSON.stringify(
        {
          name: pkgName,
          version: "0.0.0",
          main: "./src/index.ts",
          exports: { ".": { source: "./src/index.ts", default: "./src/index.ts" } },
          dependencies: deps,
        },
        null,
        2,
      ) + "\n",
    );
    writeFileSync(
      join(pkgDir, "tsconfig.json"),
      JSON.stringify(
        {
          compilerOptions: {
            target: "ES2022",
            module: "ESNext",
            moduleResolution: "Bundler",
            strict: true,
            paths: { "@/*": ["./src/*"] },
          },
          include: ["src"],
        },
        null,
        2,
      ) + "\n",
    );
    const exports = [];
    for (let i = 0; i < perPkg; i++) {
      const lines = [];
      if (i > 0) lines.push(`import { v${i - 1} } from "./m${i - 1}";`);
      if (i > 3) lines.push(`import { v${i - 3} } from "@/m${i - 3}";`);
      if (p > 0 && i % 5 === 0) {
        lines.push(`import { pkgExport } from "@repo/pkg-${String(p - 1).padStart(2, "0")}";`);
      }
      if (i % 9 === 0) lines.push('import _ from "lodash";');
      lines.push(`export const v${i} = ${total};`);
      const body = realisticBody(total);
      if (body) lines.push(body);
      writeFileSync(join(pkgDir, "src", `m${i}.ts`), lines.join("\n") + "\n");
      exports.push(`export { v${i} } from "./m${i}";`);
      total++;
    }
    exports.push(`export const pkgExport = ${p};`);
    writeFileSync(join(pkgDir, "src", "index.ts"), exports.join("\n") + "\n");
  }
  console.log(`${total} modules across ${pkgCount} workspace packages -> ${dir}`);
}
