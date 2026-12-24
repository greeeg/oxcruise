// Wall time and peak memory: oxcruise vs Knip on synthetic TypeScript dead-code repositories.
//
//   cargo build --release -p oxcruise
//   npm install --prefix tasks/benchmark
//   node tasks/benchmark/knip.mjs [--sizes 1000,5000,20000] [--runs 3] [--timeout 300] [--skip-knip]
//
// Measures both normal mode and `--production` mode with aligned dead-code checks:
//   - oxcruise: unused-modules, unused-exports, unused-packages (all 4 sections), `-f json`
//   - Knip: --no-progress --reporter json --no-cache
//           --include files,dependencies,devDependencies,exports,types,duplicates,enumMembers,nsMembers
//
// Peak RSS comes from getrusage(RUSAGE_CHILDREN) via python3 (Linux/macOS). Prints a Markdown table.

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
const skipKnip = process.argv.includes("--skip-knip");

const oxcruise = join(repo, "target/release/oxcruise");
const knipBin = join(here, "node_modules/knip/bin/knip.js");
const knipPkg = join(here, "node_modules/knip/package.json");
if (!existsSync(oxcruise)) {
  console.error("build first: cargo build --release -p oxcruise");
  process.exit(2);
}
const haveKnip = !skipKnip && existsSync(knipBin);
const knipVersion = existsSync(knipPkg)
  ? JSON.parse(readFileSync(knipPkg, "utf8")).version
  : "unknown";

const RUSAGE = `
import os, resource, subprocess, sys, time
t0 = time.perf_counter()
child = subprocess.Popen(sys.argv[1:], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
try:
    _, err = child.communicate(timeout=float(os.environ["BENCH_TIMEOUT"]))
    code = child.returncode
except subprocess.TimeoutExpired:
    child.kill()
    _, err = child.communicate()
    code = 124
elapsed = time.perf_counter() - t0
sys.stderr.buffer.write(err)
rss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
sys.stderr.write("\\n%d %.6f\\n" % (rss // 1024 if sys.platform == "darwin" else rss, elapsed))
sys.exit(code)
`;

const python = existsSync("/usr/bin/python3") ? "/usr/bin/python3" : "python3";

function measure(cmd, args, cwd) {
  let best = Infinity;
  let rss = 0;
  for (let i = 0; i < runs; i++) {
    const r = spawnSync(python, ["-c", RUSAGE, cmd, ...args], {
      cwd,
      encoding: "utf8",
      maxBuffer: 1 << 30,
      env: { ...process.env, BENCH_TIMEOUT: String(timeout) },
    });
    const [kbStr, secsStr] = (r.stderr ?? "").trim().split("\n").at(-1).split(" ");
    const kb = Number(kbStr);
    const secs = Number(secsStr);
    if (r.status === 124)
      return {
        secs: timeout,
        mb: kb / 1024,
        timedOut: true,
      };
    if (r.status !== 0 && r.status !== 1)
      throw new Error(`${cmd} exited ${r.status}\n${r.stderr.slice(-500)}`);
    best = Math.min(best, secs);
    rss = Math.max(rss, kb / 1024);
  }
  return { secs: best, mb: rss };
}

function sanityCheck(cmd, args, cwd, label) {
  const r = spawnSync(cmd, args, { cwd, encoding: "utf8", maxBuffer: 1 << 30 });
  if (r.status !== 0 && r.status !== 1) {
    throw new Error(`${label} sanity check failed (exit ${r.status}): ${r.stderr.slice(-500)}`);
  }
  const parsed = JSON.parse(r.stdout);
  if (label === "oxcruise") {
    if (!parsed.violations || parsed.violations.length === 0) {
      throw new Error("oxcruise reported 0 violations on synthetic dead-code repo");
    }
    return parsed.violations.length;
  }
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
  if (issues === 0) {
    throw new Error("Knip reported 0 issues on synthetic dead-code repo");
  }
  return issues;
}

const KNIP_INCLUDE = "files,dependencies,exports,types,duplicates,enumMembers,namespaceMembers";

const rows = [];
const tmpBase = process.platform === "darwin" && existsSync("/tmp") ? "/tmp" : tmpdir();
const tmp = mkdtempSync(join(tmpBase, "oxcruise-knip-bench-"));
try {
  const oxCfg = join(tmp, "oxcruiserc.json");
  writeFileSync(
    oxCfg,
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
        oxCfg,
        "-f",
        "json",
        ...(production ? ["--production"] : []),
        "src",
      ];
      const knipArgs = [
        knipBin,
        "--no-progress",
        "--reporter",
        "json",
        "--include",
        KNIP_INCLUDE,
        ...(production ? ["--production"] : []),
      ];

      // Sanity-check smallest size to ensure both tools actually find dead code.
      if (n === sizes[0]) {
        const oxCount = sanityCheck(oxcruise, oxArgs, dir, "oxcruise");
        const knipCount = haveKnip ? sanityCheck(process.execPath, knipArgs, dir, "knip") : null;
        console.error(
          `[sanity] ${label}: oxcruise=${oxCount} violations` +
            (knipCount !== null ? `, knip=${knipCount} issues` : ""),
        );
      }

      const ox = measure(oxcruise, oxArgs, dir);
      const kn = haveKnip ? measure(process.execPath, knipArgs, dir) : null;
      rows.push({ label, ox, kn });
    }
  }
} finally {
  rmSync(tmp, { recursive: true, force: true });
}

const fmt = (m) =>
  m ? `${m.timedOut ? "> " : ""}${m.secs.toFixed(2)} s / ${m.mb.toFixed(0)} MB` : "n/a";
console.log(
  `\nbest of ${runs} runs, ${cpus().length} cores (${cpus()[0].model.trim()}), node ${process.version}, knip ${knipVersion}\n`,
);
console.log(`| target | oxcruise (time / peak RSS) | Knip ${knipVersion} | speedup |`);
console.log("|---|---|---|---|");
for (const r of rows) {
  console.log(
    `| ${r.label} | ${fmt(r.ox)} | ${fmt(r.kn)} | ${r.kn ? `${r.kn.timedOut ? "> " : ""}${(r.kn.secs / r.ox.secs).toFixed(0)}x` : ""} |`,
  );
}
