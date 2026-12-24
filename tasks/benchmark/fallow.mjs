// Wall time and peak memory: oxcruise vs Fallow on synthetic TypeScript dead-code and JS cycle repositories.
//
//   cargo build --release -p oxcruise
//   npm install --prefix tasks/benchmark
//   node tasks/benchmark/fallow.mjs [--sizes 1000,5000,20000] [--runs 3] [--timeout 300] [--skip-fallow]
//
// Measures two suites:
//   1. Dead code (TS, normal and `--production`):
//      - oxcruise: unused-modules, unused-exports, unused-packages (all 4 sections), `-f json`
//      - Fallow: `dead-code -f json -q`, both cold (`--no-cache`) and warm cache
//   2. Circular dependencies (JS):
//      - oxcruise: circular-dependencies, `-f json`
//      - Fallow: `architecture --only-rules cycles -f json -q`, both cold (`--no-cache`) and warm cache
//
// Wall time is measured directly around the child process; peak RSS comes from `/usr/bin/time`
// (`-l` on macOS, `-v` on Linux). Prints Markdown tables.

import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { cpus, tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const repo = join(here, "../..");
const arg = (n, d) => (process.argv.includes(n) ? process.argv[process.argv.indexOf(n) + 1] : d);
const sizes = arg("--sizes", "1000,5000,20000").split(",").map(Number);
const runs = Number(arg("--runs", "3"));
const timeout = Number(arg("--timeout", "300"));
const skipFallow = process.argv.includes("--skip-fallow");

const oxcruise = join(repo, "target/release/oxcruise");
if (!existsSync(oxcruise)) {
  console.error("build first: cargo build --release -p oxcruise");
  process.exit(2);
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
const fallowPkg = join(here, "node_modules/fallow/package.json");
const haveFallow = fallowBin !== null;
const fallowVersion = existsSync(fallowPkg)
  ? JSON.parse(readFileSync(fallowPkg, "utf8")).version
  : "unknown";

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
      throw new Error(`${cmd} exited ${r.status}\n${(r.stderr ?? "").slice(-500)}`);
    }
    best = Math.min(best, secs);
  }
  const mb = measureRssMb(cmd, args, cwd);
  return { secs: best, mb };
}

const FALLOW_META_KEYS = new Set(["workspace_diagnostics", "next_steps"]);

function sanityCheck(cmd, args, cwd, label) {
  const r = spawnSync(cmd, args, { cwd, encoding: "utf8", maxBuffer: 1 << 30 });
  if (r.status !== 0 && r.status !== 1) {
    throw new Error(`${label} sanity check failed (exit ${r.status}): ${r.stderr.slice(-500)}`);
  }
  const parsed = JSON.parse(r.stdout);
  if (label === "oxcruise") {
    if (!parsed.violations || parsed.violations.length === 0) {
      throw new Error("oxcruise reported 0 violations on synthetic benchmark repo");
    }
    return parsed.violations.length;
  }
  let findings = 0;
  if (Array.isArray(parsed.findings)) {
    findings = parsed.findings.length;
  } else if (typeof parsed.total_findings === "number") {
    findings = parsed.total_findings;
  } else if (typeof parsed.summary?.total_findings === "number") {
    findings = parsed.summary.total_findings;
  } else {
    for (const [key, val] of Object.entries(parsed)) {
      if (!FALLOW_META_KEYS.has(key) && Array.isArray(val)) {
        findings += val.length;
      }
    }
  }
  if (findings === 0) {
    throw new Error("Fallow reported 0 findings on synthetic benchmark repo");
  }
  return findings;
}

const deadRows = [];
const cycleRows = [];
const tmpBase = process.platform === "darwin" && existsSync("/tmp") ? "/tmp" : tmpdir();
const tmp = mkdtempSync(join(tmpBase, "oxcruise-fallow-bench-"));
try {
  // 1. Dead-code suite (TS)
  const oxDeadCfg = join(tmp, "oxcruise-dead.json");
  writeFileSync(
    oxDeadCfg,
    JSON.stringify({
      categories: { correctness: "off", suspicious: "off" },
      rules: {
        "unused-modules": "error",
        "unused-exports": "error",
        "unused-packages": {
          level: "error",
          sections: ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"],
        },
      },
    }),
  );

  for (const n of sizes) {
    const dir = join(tmp, `synthetic-unused-${n}`);
    execFileSync(
      process.execPath,
      [join(here, "generate.mjs"), dir, String(n), "--ts", "--unused"],
      {
        stdio: "ignore",
      },
    );

    for (const production of [false, true]) {
      const label = production
        ? `synthetic ${n.toLocaleString("en")} modules (TS, --production)`
        : `synthetic ${n.toLocaleString("en")} modules (TS)`;
      const oxArgs = [
        "--config",
        oxDeadCfg,
        "-f",
        "json",
        ...(production ? ["--production"] : []),
        "src",
      ];
      const fwColdArgs = [
        "dead-code",
        "--no-cache",
        "-f",
        "json",
        "-q",
        ...(production ? ["--production"] : []),
      ];
      const fwWarmArgs = ["dead-code", "-f", "json", "-q", ...(production ? ["--production"] : [])];

      if (n === sizes[0]) {
        const oxCount = sanityCheck(oxcruise, oxArgs, dir, "oxcruise");
        const fwCount = haveFallow ? sanityCheck(fallowBin, fwColdArgs, dir, "fallow") : null;
        console.error(
          `[sanity dead-code] ${label}: oxcruise=${oxCount} violations` +
            (fwCount !== null ? `, fallow=${fwCount} findings` : ""),
        );
      }

      const ox = measure(oxcruise, oxArgs, dir);
      const fwCold = haveFallow ? measure(fallowBin, fwColdArgs, dir) : null;
      let fwWarm = null;
      if (haveFallow) {
        spawnSync(fallowBin, fwWarmArgs, { cwd: dir, stdio: "ignore" });
        fwWarm = measure(fallowBin, fwWarmArgs, dir);
      }
      deadRows.push({ label, ox, fwCold, fwWarm });
    }
  }

  // 2. Circular-dependencies suite (JS)
  const oxCycleCfg = join(tmp, "oxcruise-cycles.json");
  writeFileSync(
    oxCycleCfg,
    JSON.stringify({
      categories: { correctness: "off", suspicious: "off" },
      rules: { "circular-dependencies": "error" },
    }),
  );

  for (const n of sizes) {
    const dir = join(tmp, `synthetic-cycles-${n}`);
    execFileSync(process.execPath, [join(here, "generate.mjs"), dir, String(n)], {
      stdio: "ignore",
    });

    const label = `synthetic ${n.toLocaleString("en")} modules (JS)`;
    const oxArgs = ["--config", oxCycleCfg, "-f", "json", "."];
    const fwColdArgs = ["architecture", "--only-rules", "cycles", "--no-cache", "-f", "json", "-q"];
    const fwWarmArgs = ["architecture", "--only-rules", "cycles", "-f", "json", "-q"];

    if (n === sizes[0]) {
      const oxCount = sanityCheck(oxcruise, oxArgs, dir, "oxcruise");
      const fwCount = haveFallow ? sanityCheck(fallowBin, fwColdArgs, dir, "fallow") : null;
      console.error(
        `[sanity cycles] ${label}: oxcruise=${oxCount} violations` +
          (fwCount !== null ? `, fallow=${fwCount} findings` : ""),
      );
    }

    const ox = measure(oxcruise, oxArgs, dir);
    const fwCold = haveFallow ? measure(fallowBin, fwColdArgs, dir) : null;
    let fwWarm = null;
    if (haveFallow) {
      spawnSync(fallowBin, fwWarmArgs, { cwd: dir, stdio: "ignore" });
      fwWarm = measure(fallowBin, fwWarmArgs, dir);
    }
    cycleRows.push({ label, ox, fwCold, fwWarm });
  }
} finally {
  rmSync(tmp, { recursive: true, force: true });
}

const fmt = (m) =>
  m
    ? `${m.timedOut ? "> " : ""}${m.secs.toFixed(3)} s / ${Number.isNaN(m.mb) ? "n/a" : `${m.mb.toFixed(0)} MB`}`
    : "n/a";
const speedup = (a, b) =>
  a && b ? `${a.timedOut ? "> " : ""}${(a.secs / b.secs).toFixed(1)}x` : "";

console.log(
  `\nbest of ${runs} runs, ${cpus().length} cores (${cpus()[0].model.trim()}), node ${process.version}, fallow ${fallowVersion}\n`,
);

console.log("### Dead code (TypeScript)\n");
console.log(
  `| target | oxcruise (cold) | Fallow ${fallowVersion} (cold \`--no-cache\`) | Fallow ${fallowVersion} (warm cache) | speedup (vs cold) |`,
);
console.log("|---|---|---|---|---|");
for (const r of deadRows) {
  console.log(
    `| ${r.label} | ${fmt(r.ox)} | ${fmt(r.fwCold)} | ${fmt(r.fwWarm)} | ${speedup(r.fwCold, r.ox)} |`,
  );
}

console.log("\n### Circular dependencies (JavaScript)\n");
console.log(
  `| target | oxcruise (cold) | Fallow ${fallowVersion} (cold \`--no-cache\`) | Fallow ${fallowVersion} (warm cache) | speedup (vs cold) |`,
);
console.log("|---|---|---|---|---|");
for (const r of cycleRows) {
  console.log(
    `| ${r.label} | ${fmt(r.ox)} | ${fmt(r.fwCold)} | ${fmt(r.fwWarm)} | ${speedup(r.fwCold, r.ox)} |`,
  );
}
