// Wall time and peak memory: oxcruise vs Knip, dependency-cruiser, and Fallow on a pinned
// real-world TypeScript monorepo (see tasks/benchmark/real-world/target.json).
//
//   cargo build --release -p oxcruise
//   npm install --prefix tasks/benchmark
//   node tasks/benchmark/real-world.mjs [--setup] [--force] [--suite all|dead-code|cycles]
//                                       [--runs 3] [--timeout 300]
//                                       [--skip-knip] [--skip-fallow] [--skip-depcruise]
//                                       [--skip-production]
//
// The target repo is shallow-cloned into git-ignored `tasks/benchmark/.cache/<name>/` at the exact
// pinned commit in `real-world/target.json`. All tool configs live in `real-world/configs/`.

import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, rmSync } from "node:fs";
import { cpus } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const repo = join(here, "../..");
const realWorldDir = join(here, "real-world");
const configsDir = join(realWorldDir, "configs");
const target = JSON.parse(readFileSync(join(realWorldDir, "target.json"), "utf8"));
const cacheDir = join(here, ".cache", target.name);

const arg = (n, d) => (process.argv.includes(n) ? process.argv[process.argv.indexOf(n) + 1] : d);
const flag = (n) => process.argv.includes(n);

const suite = arg("--suite", "all");
const runs = Number(arg("--runs", "3"));
const timeout = Number(arg("--timeout", "300"));
const doSetup = flag("--setup");
const setupOnly = flag("--setup-only");
const forceSetup = flag("--force");
const skipKnip = flag("--skip-knip");
const skipFallow = flag("--skip-fallow");
const skipDepcruise = flag("--skip-depcruise");
const skipProduction = flag("--skip-production");

if (!["all", "dead-code", "cycles"].includes(suite)) {
  console.error(`invalid --suite "${suite}" (expected all, dead-code, or cycles)`);
  process.exit(2);
}

function gitHead(dir) {
  const r = spawnSync("git", ["-C", dir, "rev-parse", "HEAD"], { encoding: "utf8" });
  return r.status === 0 ? r.stdout.trim() : null;
}

function ensureCheckout() {
  const head = existsSync(cacheDir) ? gitHead(cacheDir) : null;
  if (head === target.commit && !forceSetup) {
    return;
  }
  if (existsSync(cacheDir) && !forceSetup && !doSetup) {
    console.error(
      `cached ${cacheDir} is at ${head ?? "unknown"}, expected ${target.commit}.\n` +
        `Re-run with --setup --force to re-fetch the pinned commit.`,
    );
    process.exit(2);
  }
  if (existsSync(cacheDir)) {
    rmSync(cacheDir, { recursive: true, force: true });
  }
  mkdirSync(cacheDir, { recursive: true });
  console.error(
    `[setup] shallow-cloning ${target.repo} (${target.ref} @ ${target.commit.slice(0, 8)}) into ${cacheDir}...`,
  );
  execFileSync("git", ["-C", cacheDir, "init", "-q"], { stdio: "inherit" });
  execFileSync("git", ["-C", cacheDir, "fetch", "--depth", "1", target.repo, target.commit], {
    stdio: "inherit",
  });
  execFileSync("git", ["-C", cacheDir, "checkout", "-q", "--detach", "FETCH_HEAD"], {
    stdio: "inherit",
  });
  const actual = gitHead(cacheDir);
  if (actual !== target.commit) {
    throw new Error(`checked out ${actual}, expected ${target.commit}`);
  }
}

ensureCheckout();
if (setupOnly) {
  console.error(`[setup] ready: ${cacheDir} @ ${target.commit}`);
  process.exit(0);
}

const oxcruise = join(repo, "target/release/oxcruise");
if (!existsSync(oxcruise)) {
  console.error("build first: cargo build --release -p oxcruise");
  process.exit(2);
}

function readPkgVersion(pkgPath) {
  return existsSync(pkgPath) ? JSON.parse(readFileSync(pkgPath, "utf8")).version : "unknown";
}

function resolveFallowBin() {
  const exe = process.platform === "win32" ? "fallow.exe" : "fallow";
  const candidates = [
    join(here, `node_modules/@fallow-cli/${process.platform}-${process.arch}/${exe}`),
    join(here, `node_modules/@fallow-cli/${process.platform}-${process.arch}-gnu/${exe}`),
    join(here, `node_modules/.bin/${exe}`),
  ];
  return candidates.find((p) => existsSync(p)) ?? null;
}

const fallowBin = skipFallow ? null : resolveFallowBin();
const haveFallow = fallowBin !== null;
const fallowVersion = readPkgVersion(join(here, "node_modules/fallow/package.json"));

const knipBin = join(here, "node_modules/knip/bin/knip.js");
const haveKnip = !skipKnip && existsSync(knipBin);
const knipVersion = readPkgVersion(join(here, "node_modules/knip/package.json"));

const depcruiseBin = join(here, "node_modules/dependency-cruiser/bin/dependency-cruiser.mjs");
const depcruiseWrapper = join(realWorldDir, "run-depcruise.mjs");
const haveDepcruise = !skipDepcruise && existsSync(depcruiseBin);
const depcruiseVersion = readPkgVersion(join(here, "node_modules/dependency-cruiser/package.json"));
const nodeMajor = Number(process.versions.node.split(".")[0]);
const depcruiseUseWrapper = nodeMajor === 23 || nodeMajor === 25;

if (haveDepcruise && depcruiseUseWrapper && (suite === "all" || suite === "cycles")) {
  console.error(
    `[note] Node ${process.version} is not in dependency-cruiser's CLI engine list; using programmatic cruise() wrapper.`,
  );
}

function measureRssMb(cmd, args, cwd) {
  if (process.platform === "darwin") {
    const r = spawnSync("/usr/bin/time", ["-l", cmd, ...args], {
      cwd,
      stdio: ["ignore", "ignore", "pipe"],
      encoding: "utf8",
      timeout: timeout * 1000,
    });
    const m = (r.stderr ?? "").match(/(\d+)\s+maximum resident set size/);
    return m ? Number(m[1]) / (1024 * 1024) : NaN;
  }
  if (process.platform === "linux" && existsSync("/usr/bin/time")) {
    const r = spawnSync("/usr/bin/time", ["-v", cmd, ...args], {
      cwd,
      stdio: ["ignore", "ignore", "pipe"],
      encoding: "utf8",
      timeout: timeout * 1000,
    });
    const m = (r.stderr ?? "").match(/Maximum resident set size \(kbytes\):\s*(\d+)/);
    return m ? Number(m[1]) / 1024 : NaN;
  }
  return NaN;
}

function measure(cmd, args, cwd) {
  let best = Infinity;
  for (let i = 0; i < runs; i++) {
    const t0 = performance.now();
    const r = spawnSync(cmd, args, {
      cwd,
      stdio: ["ignore", "ignore", "pipe"],
      encoding: "utf8",
      timeout: timeout * 1000,
    });
    const secs = (performance.now() - t0) / 1000;
    if (r.error?.code === "ETIMEDOUT") {
      return { secs: timeout, mb: NaN, timedOut: true };
    }
    if (r.status !== 0 && r.status !== 1) {
      throw new Error(`${cmd} exited ${r.status}\n${(r.stderr ?? "").slice(-800)}`);
    }
    best = Math.min(best, secs);
  }
  const mb = measureRssMb(cmd, args, cwd);
  return { secs: best, mb };
}

const FALLOW_META_KEYS = new Set(["workspace_diagnostics", "next_steps"]);

function sanityCheck(cmd, args, cwd, label) {
  const r = spawnSync(cmd, args, {
    cwd,
    encoding: "utf8",
    maxBuffer: 1 << 30,
    timeout: timeout * 1000,
  });
  if (r.error?.code === "ETIMEDOUT") {
    return { timedOut: true };
  }
  if (r.status !== 0 && r.status !== 1) {
    throw new Error(
      `${label} sanity check failed (exit ${r.status}): ${(r.stderr ?? "").slice(-800)}`,
    );
  }
  const parsed = JSON.parse(r.stdout);
  if (label === "oxcruise") {
    return {
      modules: parsed.summary?.totalModules ?? null,
      edges: parsed.summary?.totalDependencies ?? null,
      count: parsed.violations?.length ?? 0,
    };
  }
  if (label === "knip") {
    const files = parsed.files?.length ?? 0;
    const issues = (parsed.issues ?? []).reduce(
      (acc, item) =>
        acc +
        (item.dependencies?.length ?? 0) +
        (item.devDependencies?.length ?? 0) +
        (item.exports?.length ?? 0) +
        (item.types?.length ?? 0) +
        (item.enumMembers ? Object.values(item.enumMembers).flat().length : 0) +
        (item.nsMembers ? Object.values(item.nsMembers).flat().length : 0) +
        (item.duplicates?.length ?? 0),
      files,
    );
    return { count: issues, files };
  }
  if (label === "fallow") {
    let findings = 0;
    if (typeof parsed.total_findings === "number") {
      findings = parsed.total_findings;
    } else if (Array.isArray(parsed.findings)) {
      findings = parsed.findings.length;
    } else if (typeof parsed.summary?.total_findings === "number") {
      findings = parsed.summary.total_findings;
    } else {
      for (const [key, val] of Object.entries(parsed)) {
        if (!FALLOW_META_KEYS.has(key) && Array.isArray(val)) {
          findings += val.length;
        }
      }
    }
    return { count: findings };
  }
  if (label === "dependency-cruiser") {
    return {
      modules: parsed.modules?.length ?? null,
      count: parsed.summary?.violations?.length ?? 0,
    };
  }
  return { count: 0 };
}

const oxDeadCfg = join(configsDir, "oxcruise.dead-code.json");
const oxCycleCfg = join(configsDir, "oxcruise.cycles.json");
const knipCfg = join(configsDir, "knip.json");
const fallowCfg = join(configsDir, ".fallowrc.json");
const depcruiseCfg = join(configsDir, "dependency-cruiser.json");

const KNIP_INCLUDE = "files,dependencies,exports,types,duplicates,enumMembers,namespaceMembers";

let moduleCount = null;
const deadRows = [];
const cycleRows = [];

if (suite === "all" || suite === "dead-code") {
  const modes = skipProduction ? [false] : [false, true];
  for (const production of modes) {
    const label = production
      ? `${target.name} (${target.ref}, --production)`
      : `${target.name} (${target.ref})`;

    const oxArgs = [
      "--config",
      oxDeadCfg,
      "-f",
      "json",
      ...(production ? ["--production"] : []),
      ...target.entries,
    ];
    const fwColdArgs = [
      "--config",
      fallowCfg,
      "dead-code",
      "--no-cache",
      "-f",
      "json",
      "-q",
      ...(production ? ["--production"] : []),
    ];
    const fwWarmArgs = [
      "--config",
      fallowCfg,
      "dead-code",
      "-f",
      "json",
      "-q",
      ...(production ? ["--production"] : []),
    ];
    const knipArgs = [
      knipBin,
      "--config",
      knipCfg,
      "--no-progress",
      "--reporter",
      "json",
      "--include",
      KNIP_INCLUDE,
      ...(production ? ["--production"] : []),
    ];

    const oxSanity = sanityCheck(oxcruise, oxArgs, cacheDir, "oxcruise");
    if (oxSanity.modules !== null && moduleCount === null) moduleCount = oxSanity.modules;
    const fwSanity = haveFallow ? sanityCheck(fallowBin, fwColdArgs, cacheDir, "fallow") : null;
    const knSanity = haveKnip ? sanityCheck(process.execPath, knipArgs, cacheDir, "knip") : null;
    console.error(
      `[sanity dead-code] ${label}: oxcruise=${oxSanity.count} violations (${oxSanity.modules} modules)` +
        (fwSanity ? `, fallow=${fwSanity.count} findings` : "") +
        (knSanity ? `, knip=${knSanity.count} issues (${knSanity.files} files)` : ""),
    );

    const ox = measure(oxcruise, oxArgs, cacheDir);
    const fwCold = haveFallow ? measure(fallowBin, fwColdArgs, cacheDir) : null;
    let fwWarm = null;
    if (haveFallow) {
      spawnSync(fallowBin, fwWarmArgs, { cwd: cacheDir, stdio: "ignore" });
      fwWarm = measure(fallowBin, fwWarmArgs, cacheDir);
    }
    const kn = haveKnip ? measure(process.execPath, knipArgs, cacheDir) : null;
    deadRows.push({ label, ox, fwCold, fwWarm, kn });
  }
}

if (suite === "all" || suite === "cycles") {
  const label = `${target.name} (${target.ref})`;
  const oxArgs = ["--config", oxCycleCfg, "-f", "json", ...target.entries];
  const fwColdArgs = [
    "--config",
    fallowCfg,
    "architecture",
    "--only-rules",
    "cycles",
    "--no-cache",
    "-f",
    "json",
    "-q",
  ];
  const fwWarmArgs = [
    "--config",
    fallowCfg,
    "architecture",
    "--only-rules",
    "cycles",
    "-f",
    "json",
    "-q",
  ];
  const dcArgs = depcruiseUseWrapper
    ? [depcruiseWrapper, "--config", depcruiseCfg, ...target.entries]
    : [depcruiseBin, "--config", depcruiseCfg, "-T", "json", ...target.entries];

  const oxSanity = sanityCheck(oxcruise, oxArgs, cacheDir, "oxcruise");
  if (oxSanity.modules !== null && moduleCount === null) moduleCount = oxSanity.modules;
  const fwSanity = haveFallow ? sanityCheck(fallowBin, fwColdArgs, cacheDir, "fallow") : null;
  const dcSanity = haveDepcruise
    ? sanityCheck(process.execPath, dcArgs, cacheDir, "dependency-cruiser")
    : null;
  console.error(
    `[sanity cycles] ${label}: oxcruise=${oxSanity.count} cycles (${oxSanity.modules} modules)` +
      (fwSanity ? `, fallow=${fwSanity.count} cycles` : "") +
      (dcSanity
        ? dcSanity.timedOut
          ? `, dependency-cruiser=timed out (>${timeout}s)`
          : `, dependency-cruiser=${dcSanity.count} violations (${dcSanity.modules} modules)`
        : ""),
  );

  const ox = measure(oxcruise, oxArgs, cacheDir);
  const fwCold = haveFallow ? measure(fallowBin, fwColdArgs, cacheDir) : null;
  let fwWarm = null;
  if (haveFallow) {
    spawnSync(fallowBin, fwWarmArgs, { cwd: cacheDir, stdio: "ignore" });
    fwWarm = measure(fallowBin, fwWarmArgs, cacheDir);
  }
  const dc = haveDepcruise ? measure(process.execPath, dcArgs, cacheDir) : null;
  cycleRows.push({ label, ox, fwCold, fwWarm, dc });
}

const fmt = (m) =>
  m
    ? `${m.timedOut ? "> " : ""}${m.secs.toFixed(2)} s / ${Number.isNaN(m.mb) ? "n/a" : `${m.mb.toFixed(0)} MB`}`
    : "n/a";
const speedup = (a, b) =>
  a && b ? `${a.timedOut ? "> " : ""}${(a.secs / b.secs).toFixed(1)}x` : "n/a";

console.log(
  `\ntarget: ${target.repo.replace(/\.git$/, "")} ${target.ref} (${target.commit.slice(0, 8)})` +
    (moduleCount !== null ? `, ${moduleCount.toLocaleString("en")} modules` : ""),
);
console.log(
  `best of ${runs} runs, ${cpus().length} cores (${cpus()[0].model.trim()}), node ${process.version}, ` +
    `knip ${knipVersion}, fallow ${fallowVersion}, dependency-cruiser ${depcruiseVersion}\n`,
);

if (deadRows.length > 0) {
  console.log("### Dead code\n");
  console.log(
    `| target | oxcruise (cold) | Fallow ${fallowVersion} (cold \`--no-cache\`) | Fallow ${fallowVersion} (warm cache) | Knip ${knipVersion} | speedup vs Fallow (cold) | speedup vs Knip |`,
  );
  console.log("|---|---|---|---|---|---|---|");
  for (const r of deadRows) {
    console.log(
      `| ${r.label} | ${fmt(r.ox)} | ${fmt(r.fwCold)} | ${fmt(r.fwWarm)} | ${fmt(r.kn)} | ${speedup(r.fwCold, r.ox)} | ${speedup(r.kn, r.ox)} |`,
    );
  }
  console.log("");
}

if (cycleRows.length > 0) {
  console.log("### Circular dependencies\n");
  console.log(
    `| target | oxcruise (cold) | Fallow ${fallowVersion} (cold \`--no-cache\`) | Fallow ${fallowVersion} (warm cache) | dependency-cruiser ${depcruiseVersion} | speedup vs Fallow (cold) | speedup vs depcruise |`,
  );
  console.log("|---|---|---|---|---|---|---|");
  for (const r of cycleRows) {
    console.log(
      `| ${r.label} | ${fmt(r.ox)} | ${fmt(r.fwCold)} | ${fmt(r.fwWarm)} | ${fmt(r.dc)} | ${speedup(r.fwCold, r.ox)} | ${speedup(r.dc, r.ox)} |`,
    );
  }
}
