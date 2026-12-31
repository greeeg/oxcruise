# Benchmark results

Measured 2026-12-31 on an 11-core Apple M3 Pro (macOS), oxcruise built with
`cargo build --release -p oxcruise` (thin LTO), dependency-cruiser 18.9.1, Knip 6.59.0, and Fallow 4.2.0.
One machine, one day: treat the shape of the numbers, not the individual digits, as the result.

## Real-world monorepo (`node tasks/benchmark/real-world.mjs`)

Pinned shallow clone of [`twentyhq/twenty`](https://github.com/twentyhq/twenty) `v2.9.0`
(`b53f1832`, 20,437 modules across 19 TypeScript workspaces, without `node_modules` installed).
All four tools use tracked configs in [real-world/configs](real-world/configs) aligned to exclude
`packages/twenty-apps/**` and build directories, best of 3 runs, JSON output discarded.

### Dead code

- **oxcruise**: `unused-modules`, `unused-exports`, `unused-packages` (all 4 sections), `-f json`.
- **Fallow 4.2.0**: `dead-code -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- **Knip 6.59.0**: `--no-progress --reporter json --include files,dependencies,exports,types,duplicates,enumMembers,namespaceMembers`
  (with JS/TS tool-config plugins that require uninstalled `node_modules` disabled in `configs/knip.json`).
- Sanity check: oxcruise reported 7,062 violations (7,199 in `--production`), Fallow reported 3,715
  findings (3,835 in `--production`), and Knip reported 2,262 issues (2,065 in `--production`).

| target | oxcruise (cold) | Fallow 4.2.0 (cold `--no-cache`) | Fallow 4.2.0 (warm cache) | Knip 6.59.0 | speedup vs Fallow (cold) | speedup vs Knip |
| --- | --- | --- | --- | --- | --- | --- |
| twenty (v2.9.0) | 0.27 s / 253 MB | 1.33 s / 540 MB | 1.28 s / 527 MB | 2.73 s / 849 MB | 5.0x | 10.2x |
| twenty (v2.9.0, `--production`) | 0.28 s / 239 MB | 2.08 s / 710 MB | 1.56 s / 736 MB | 2.52 s / 594 MB | 7.3x | 8.9x |

### Circular dependencies

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.2.0**: `architecture --only-rules cycles -f json -q`, cold (`--no-cache`) and warm cache.
- **dependency-cruiser 18.9.1**: `no-circular` (`tsPreCompilationDeps: false`, `tsconfig.base.json`), JSON output.
- Sanity check: oxcruise reported 173 cycles (20,437 modules), Fallow reported 98 cycles, and
  dependency-cruiser reported 4 violations (29,329 modules).

| target | oxcruise (cold) | Fallow 4.2.0 (cold `--no-cache`) | Fallow 4.2.0 (warm cache) | dependency-cruiser 18.9.1 | speedup vs Fallow (cold) | speedup vs depcruise |
| --- | --- | --- | --- | --- | --- | --- |
| twenty (v2.9.0) | 0.25 s / 211 MB | 1.23 s / 532 MB | 1.00 s / 533 MB | 35.22 s / 1671 MB | 4.8x | 138.8x |

- On `twentyhq/twenty` (`v2.9.0`), oxcruise is 4.8–7.3x faster than cold Fallow (4.0–5.6x faster
  than warm Fallow), 8.9–10.2x faster than Knip, and 138x faster than dependency-cruiser, while using
  2.1–7.9x less peak memory.

## vs dependency-cruiser (`node tasks/benchmark/dependency-cruiser.mjs`)

Same rule for both tools (`circular-dependencies` / `no-circular`, runtime cycles only), same
entries, JSON output discarded, best of 3 runs unless noted. The synthetic JS repositories are
mostly acyclic like real code (~6 imports per module, ~1 in 200 pointing back up to close a cycle).

| target | oxcruise (time / peak RSS) | dependency-cruiser 18.9.1 | speedup |
| --- | --- | --- | --- |
| synthetic 1,000 modules (JS) | 0.01 s / 20 MB | 0.35 s / 147 MB | 23x |
| synthetic 5,000 modules (JS) | 0.05 s / 48 MB | 1.10 s / 335 MB | 24x |
| synthetic 20,000 modules (JS) | 0.18 s / 105 MB | 3.61 s / 967 MB | 20x |
| synthetic 50,000 modules (JS, 1 run) | 0.53 s / 205 MB | not run | |
| synthetic 100,000 modules (JS, 1 run) | 2.02 s / 358 MB | not run | |

- oxcruise is 20–24x faster than dependency-cruiser 18.9.1 across 1k–20k modules and uses 7–9x less
  peak memory.
- At 50k–100k modules, oxcruise completes in 0.53–2.02 s with 205–358 MB peak RSS.

## vs Knip (`node tasks/benchmark/knip.mjs`)

Aligned dead-code checks on synthetic TypeScript repositories (`generate.mjs --ts --unused`):
`src/index.ts` entry point, `tsconfig.json`, `package.json` with used and unused dependencies and
devDependencies plus `scripts`, value/type/enum exports, barrel re-exports, ~10% unused exports,
~5% unreachable modules, and `*.test.ts` files for `--production` comparison.

- **oxcruise**: `unused-modules`, `unused-exports`, `unused-packages` (all 4 sections), `-f json`.
- **Knip 6.59.0**: `--no-progress --reporter json --include files,dependencies,exports,types,duplicates,enumMembers,namespaceMembers`.
- Sanity check at 1,000 modules: oxcruise reported 1,318 violations (1,365 in `--production`), Knip
  reported 1,267 issues (1,315 in `--production`).

Best of 3 runs, JSON output discarded:

| target | oxcruise (time / peak RSS) | Knip 6.59.0 | speedup |
| --- | --- | --- | --- |
| synthetic 1,000 modules (TS) | 0.02 s / 26 MB | 0.27 s / 116 MB | 17x |
| synthetic 1,000 modules (TS, `--production`) | 0.02 s / 27 MB | 0.27 s / 117 MB | 17x |
| synthetic 5,000 modules (TS) | 0.05 s / 63 MB | 0.55 s / 221 MB | 12x |
| synthetic 5,000 modules (TS, `--production`) | 0.05 s / 62 MB | 0.53 s / 221 MB | 12x |
| synthetic 20,000 modules (TS) | 0.17 s / 146 MB | 1.74 s / 521 MB | 10x |
| synthetic 20,000 modules (TS, `--production`) | 0.17 s / 148 MB | 1.61 s / 518 MB | 10x |

- oxcruise is 10–17x faster than Knip across 1k–20k TypeScript modules and uses 3.5–4.5x less peak memory.

## vs Fallow (`node tasks/benchmark/fallow.mjs`)

Direct runs of native `target/release/oxcruise` vs native `fallow 4.2.0` (`@fallow-cli/darwin-arm64/fallow`)
on the same synthetic repositories, best of 3 runs, JSON output discarded.

### Dead code (TypeScript)

- **oxcruise**: `unused-modules`, `unused-exports`, `unused-packages` (all 4 sections), `-f json`.
- **Fallow 4.2.0**: `dead-code -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- Sanity check at 1,000 modules: oxcruise reported 1,318 violations (1,365 in `--production`), Fallow
  reported 1,317 findings (1,365 in `--production`).

| target | oxcruise (cold) | Fallow 4.2.0 (cold `--no-cache`) | Fallow 4.2.0 (warm cache) | speedup (vs cold) |
| --- | --- | --- | --- | --- |
| synthetic 1,000 modules (TS) | 0.013 s / 25 MB | 0.043 s / 56 MB | 0.053 s / 50 MB | 3.4x |
| synthetic 1,000 modules (TS, `--production`) | 0.012 s / 25 MB | 0.054 s / 63 MB | 0.063 s / 60 MB | 4.3x |
| synthetic 5,000 modules (TS) | 0.047 s / 62 MB | 0.166 s / 127 MB | 0.188 s / 120 MB | 3.5x |
| synthetic 5,000 modules (TS, `--production`) | 0.039 s / 60 MB | 0.210 s / 153 MB | 0.201 s / 149 MB | 5.4x |
| synthetic 20,000 modules (TS) | 0.157 s / 150 MB | 0.756 s / 368 MB | 0.758 s / 360 MB | 4.8x |
| synthetic 20,000 modules (TS, `--production`) | 0.154 s / 152 MB | 1.060 s / 444 MB | 1.248 s / 482 MB | 6.9x |

### Circular dependencies (JavaScript)

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.2.0**: `architecture --only-rules cycles -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- Sanity check at 1,000 modules: oxcruise reported 65 cycles, Fallow reported 70 cycles.

| target | oxcruise (cold) | Fallow 4.2.0 (cold `--no-cache`) | Fallow 4.2.0 (warm cache) | speedup (vs cold) |
| --- | --- | --- | --- | --- |
| synthetic 1,000 modules (JS) | 0.010 s / 19 MB | 0.033 s / 47 MB | 0.046 s / 42 MB | 3.2x |
| synthetic 5,000 modules (JS) | 0.039 s / 47 MB | 0.098 s / 89 MB | 0.128 s / 83 MB | 2.5x |
| synthetic 20,000 modules (JS) | 0.196 s / 104 MB | 0.835 s / 219 MB | 0.627 s / 205 MB | 4.3x |

- oxcruise is 3.4–6.9x faster than Fallow on TS dead-code checks, 2.5–4.3x faster on JS circular
  dependencies, and uses 1.9–2.9x less peak memory across all sizes.

## Micro benchmarks (`cargo bench --workspace`, criterion)

| benchmark | time |
| --- | --- |
| extract one TS file, 10 imports (6 KB) | 26.0 µs (~232 MiB/s) |
| extract one TS file, 100 imports (60 KB) | 278 µs (~219 MiB/s) |
| extract one TS file, 400 imports (250 KB) | 1.48 ms (~167 MiB/s) |
| extract one MDX file, 20 imports | 5.32 µs (~499 MiB/s) |
| extract one MDX file, prose only | 1.16 µs (~1.94 GiB/s) |
| extract one MDX file, mixed prose + ESM | 8.36 µs (~278 MiB/s) |
| freeze a 50k-module / ~300k-edge graph (sort + CSR) | 3.67 ms |
| Tarjan SCC, same graph | 1.58 ms |
| BFS reachability from one module | 632 µs |
| shortest cycle for **every** cyclic edge, same graph (parallel, `oxcruise_graph` primitive) | 37.4 ms (36.0–38.9 ms) |
| `circular-dependencies` rule on the same graph, default `maxCyclesPerComponent` (100) | 3.05 ms |
| `circular-dependencies` rule on the same graph, `maxCyclesPerComponent: 0` (no limit) | 133 ms (131–135 ms) |
| export usage (`unused-exports` analysis) on a 50k-module graph with re-exports | 13.7 ms |
| file tree of a 50k-module graph | 1.68 ms |
| `folder-structure`, `require` and `allow` with a capture | 2.73 ms |
| `folder-structure`, a glob that matches every file | 2.67 ms |
| `visibility` with `folders` | 1.16 ms |
| `circular-dependencies` with `folders` | 2.59 ms |

The shortest-cycle row and the two `circular-dependencies` rows use a deliberately pathological
graph: random edges place nearly every module in one giant strongly connected component, so ~300k
breadth-first searches run without a limit. Real dependency graphs have small components. The rule
searches at most `maxCyclesPerComponent` dependencies per component, keeping its cost bounded even
on adversarial graphs (`cargo bench -p oxcruise_rules`); the rule rows include the whole engine run,
not just the searches.
