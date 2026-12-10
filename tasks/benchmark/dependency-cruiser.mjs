// Wall time and peak memory: oxcruise vs dependency-cruiser on synthetic JS repositories.
//
//   cargo build --release -p oxcruise
//   node tasks/benchmark/dependency-cruiser.mjs [--sizes 1000,5000,20000] [--runs 3] [--timeout 300] [--skip-depcruise]
//
// A command that exceeds --timeout seconds is killed and reported as "> N s" (its peak RSS is the
// number reached so far).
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
const skipDepcruise = process.argv.includes("--skip-depcruise");

const oxcruise = join(repo, "target/release/oxcruise");
const depcruise = join(
  repo,
  "tasks/conformance/node_modules/dependency-cruiser/bin/dependency-cruiser.mjs",
);
const depcruisePkg = join(repo, "tasks/conformance/node_modules/dependency-cruiser/package.json");
if (!existsSync(oxcruise)) {
  console.error("build first: cargo build --release -p oxcruise");
  process.exit(2);
}
const haveDepcruise = !skipDepcruise && existsSync(depcruise);
const depcruiseVersion = existsSync(depcruisePkg)
  ? JSON.parse(readFileSync(depcruisePkg, "utf8")).version
  : "unknown";

// Runs argv[1:], discards its stdout, forwards its stderr, then prints the child's peak RSS (KB on
// Linux, bytes on macOS) and wall time (excluding python3 start-up) as the last stderr line.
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

/** Runs a command `runs` times; returns best wall time (s) and the largest peak RSS (MB). */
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
    // exit 1 = rule violations found, which is a normal result for these runs
    if (r.status !== 0 && r.status !== 1)
      throw new Error(`${cmd} exited ${r.status}\n${r.stderr.slice(-500)}`);
    best = Math.min(best, secs);
    rss = Math.max(rss, kb / 1024);
  }
  return { secs: best, mb: rss };
}

const rows = [];
function bench(name, cwd, entries, modules) {
  // the same rule set for both tools: circular-dependencies, plus the graph itself (JSON output)
  const cfg = join(tmpdir(), "oxcruise-bench.dependency-cruiser.json");
  writeFileSync(
    cfg,
    JSON.stringify({
      forbidden: [{ name: "no-circular", severity: "error", from: {}, to: { circular: true } }],
      options: { doNotFollow: { path: "node_modules" }, tsPreCompilationDeps: false },
    }),
  );
  const oxCfg = join(tmpdir(), "oxcruise-bench.oxcruiserc.json");
  writeFileSync(
    oxCfg,
    JSON.stringify({
      categories: { correctness: "off", suspicious: "off" },
      // runtime cycles only, like the depcruise rule above
      rules: { "circular-dependencies": "error" },
    }),
  );
  const ox = measure(oxcruise, ["--config", oxCfg, "-f", "json", ...entries], cwd);
  const dc = haveDepcruise
    ? measure("node", [depcruise, "--config", cfg, "-T", "json", ...entries], cwd)
    : null;
  rows.push({ name, modules, ox, dc });
}

const tmp = mkdtempSync(join(tmpdir(), "oxcruise-bench-"));
try {
  for (const n of sizes) {
    const dir = join(tmp, `synthetic-${n}`);
    execFileSync("node", [join(here, "generate.mjs"), dir, String(n)], { stdio: "ignore" });
    bench(`synthetic ${n.toLocaleString("en")} modules (JS)`, dir, ["."], n);
  }
} finally {
  rmSync(tmp, { recursive: true, force: true });
}

const fmt = (m) =>
  m ? `${m.timedOut ? "> " : ""}${m.secs.toFixed(2)} s / ${m.mb.toFixed(0)} MB` : "n/a";
console.log(
  `\nbest of ${runs} runs, ${cpus().length} cores (${cpus()[0].model.trim()}), node ${process.version}, dependency-cruiser ${depcruiseVersion}\n`,
);
console.log(
  `| target | oxcruise (time / peak RSS) | dependency-cruiser ${depcruiseVersion} | speedup |`,
);
console.log("|---|---|---|---|");
for (const r of rows) {
  console.log(
    `| ${r.name} | ${fmt(r.ox)} | ${fmt(r.dc)} | ${r.dc ? `${r.dc.timedOut ? "> " : ""}${(r.dc.secs / r.ox.secs).toFixed(0)}x` : ""} |`,
  );
}
