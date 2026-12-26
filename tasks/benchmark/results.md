# Benchmark results

Measured 2026-12-24 / 2026-12-26 on an 11-core Apple M3 Pro (macOS), oxcruise built with
`cargo build --release -p oxcruise` (thin LTO), dependency-cruiser 18.9.1, Knip 6.58.0, and Fallow 4.0.0.
One machine, one day: treat the shape of the numbers, not the individual digits, as the result.

## Real-world monorepo (`node tasks/benchmark/real-world.mjs`)

Pinned shallow clone of [`twentyhq/twenty`](https://github.com/twentyhq/twenty) `v2.9.0`
(`b53f1832`, 20,437 modules across 19 TypeScript workspaces, without `node_modules` installed).
All four tools use tracked configs in [real-world/configs](real-world/configs) aligned to exclude
`packages/twenty-apps/**` and build directories, best of 3 runs, JSON output discarded.

### Dead code

- **oxcruise**: `unused-modules`, `unused-exports`, `unused-packages` (all 4 sections), `-f json`.
- **Fallow 4.0.0**: `dead-code -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- **Knip 6.58.0**: `--no-progress --reporter json --include files,dependencies,exports,types,duplicates,enumMembers,namespaceMembers`
  (with JS/TS tool-config plugins that require uninstalled `node_modules` disabled in `configs/knip.json`).
- Sanity check: oxcruise reported 7,062 violations (7,199 in `--production`), Fallow reported 3,652
  findings (3,798 in `--production`), and Knip reported 2,262 issues (2,065 in `--production`).

| target | oxcruise (cold) | Fallow 4.0.0 (cold `--no-cache`) | Fallow 4.0.0 (warm cache) | Knip 6.58.0 | speedup vs Fallow (cold) | speedup vs Knip |
| --- | --- | --- | --- | --- | --- | --- |
| twenty (v2.9.0) | 0.51 s / 270 MB | 1.73 s / 526 MB | 1.46 s / 558 MB | 3.98 s / 680 MB | 3.4x | 7.9x |
| twenty (v2.9.0, `--production`) | 0.50 s / 281 MB | 3.23 s / 806 MB | 2.90 s / 844 MB | 3.71 s / 596 MB | 6.4x | 7.4x |

### Circular dependencies

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.0.0**: `architecture --only-rules cycles -f json -q`, cold (`--no-cache`) and warm cache.
- **dependency-cruiser 18.9.1**: `no-circular` (`tsPreCompilationDeps: false`, `tsconfig.base.json`), JSON output.
- Sanity check: oxcruise reported 173 cycles (20,437 modules), Fallow reported 98 cycles, and
  dependency-cruiser reported 4 violations (29,329 modules).

| target | oxcruise (cold) | Fallow 4.0.0 (cold `--no-cache`) | Fallow 4.0.0 (warm cache) | dependency-cruiser 18.9.1 | speedup vs Fallow (cold) | speedup vs depcruise |
| --- | --- | --- | --- | --- | --- | --- |
| twenty (v2.9.0) | 0.43 s / 240 MB | 1.65 s / 541 MB | 1.43 s / 551 MB | 51.30 s / 1592 MB | 3.8x | 119.3x |

- On `twentyhq/twenty` (`v2.9.0`), oxcruise is 3.4–6.4x faster than cold Fallow (2.9–5.8x faster
  than warm Fallow), 7.4–7.9x faster than Knip, and 119x faster than dependency-cruiser, while using
  2.0–6.6x less peak memory.

## vs dependency-cruiser (`node tasks/benchmark/dependency-cruiser.mjs`)

Same rule for both tools (`circular-dependencies` / `no-circular`, runtime cycles only), same
entries, JSON output discarded, best of 3 runs unless noted. The synthetic JS repositories are
mostly acyclic like real code (~6 imports per module, ~1 in 200 pointing back up to close a cycle).

| target | oxcruise (time / peak RSS) | dependency-cruiser 18.9.1 | speedup |
| --- | --- | --- | --- |
| synthetic 1,000 modules (JS) | 0.02 s / 20 MB | 0.35 s / 147 MB | 22x |
| synthetic 5,000 modules (JS) | 0.04 s / 48 MB | 1.14 s / 334 MB | 27x |
| synthetic 20,000 modules (JS) | 0.17 s / 101 MB | 3.89 s / 966 MB | 22x |
| synthetic 50,000 modules (JS, 1 run) | 0.54 s / 202 MB | not run | |
| synthetic 100,000 modules (JS, 1 run) | 1.20 s / 360 MB | not run | |

- oxcruise is 22–27x faster than dependency-cruiser 18.9.1 across 1k–20k modules and uses 7–10x less
  peak memory.
- At 50k–100k modules, oxcruise completes in 0.54–1.20 s with 202–360 MB peak RSS.

## vs Knip (`node tasks/benchmark/knip.mjs`)

Aligned dead-code checks on synthetic TypeScript repositories (`generate.mjs --ts --unused`):
`src/index.ts` entry point, `tsconfig.json`, `package.json` with used and unused dependencies and
devDependencies plus `scripts`, value/type/enum exports, barrel re-exports, ~10% unused exports,
~5% unreachable modules, and `*.test.ts` files for `--production` comparison.

- **oxcruise**: `unused-modules`, `unused-exports`, `unused-packages` (all 4 sections), `-f json`.
- **Knip 6.58.0**: `--no-progress --reporter json --include files,dependencies,exports,types,duplicates,enumMembers,namespaceMembers`.
- Sanity check at 1,000 modules: oxcruise reported 1,318 violations (1,365 in `--production`), Knip
  reported 1,267 issues (1,315 in `--production`).

Best of 3 runs, JSON output discarded:

| target | oxcruise (time / peak RSS) | Knip 6.58.0 | speedup |
| --- | --- | --- | --- |
| synthetic 1,000 modules (TS) | 0.02 s / 25 MB | 0.27 s / 135 MB | 15x |
| synthetic 1,000 modules (TS, `--production`) | 0.02 s / 27 MB | 0.27 s / 139 MB | 18x |
| synthetic 5,000 modules (TS) | 0.05 s / 64 MB | 0.55 s / 324 MB | 12x |
| synthetic 5,000 modules (TS, `--production`) | 0.05 s / 65 MB | 0.54 s / 328 MB | 12x |
| synthetic 20,000 modules (TS) | 0.19 s / 153 MB | 1.65 s / 636 MB | 9x |
| synthetic 20,000 modules (TS, `--production`) | 0.17 s / 151 MB | 1.64 s / 628 MB | 10x |

- oxcruise is 9–18x faster than Knip across 1k–20k TypeScript modules and uses 4–5x less peak memory.

## vs Fallow (`node tasks/benchmark/fallow.mjs`)

Direct runs of native `target/release/oxcruise` vs native `fallow 4.0.0` (`@fallow-cli/darwin-arm64/fallow`)
on the same synthetic repositories, best of 3 runs, JSON output discarded.

### Dead code (TypeScript)

- **oxcruise**: `unused-modules`, `unused-exports`, `unused-packages` (all 4 sections), `-f json`.
- **Fallow 4.0.0**: `dead-code -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- Sanity check at 1,000 modules: oxcruise reported 1,318 violations (1,365 in `--production`), Fallow
  reported 1,317 findings (1,365 in `--production`).

| target | oxcruise (cold) | Fallow 4.0.0 (cold `--no-cache`) | Fallow 4.0.0 (warm cache) | speedup (vs cold) |
| --- | --- | --- | --- | --- |
| synthetic 1,000 modules (TS) | 0.015 s / 25 MB | 0.045 s / 55 MB | 0.050 s / 50 MB | 3.1x |
| synthetic 1,000 modules (TS, `--production`) | 0.013 s / 26 MB | 0.071 s / 67 MB | 0.094 s / 62 MB | 5.6x |
| synthetic 5,000 modules (TS) | 0.055 s / 64 MB | 0.193 s / 130 MB | 0.178 s / 121 MB | 3.5x |
| synthetic 5,000 modules (TS, `--production`) | 0.041 s / 63 MB | 0.281 s / 165 MB | 0.276 s / 160 MB | 6.9x |
| synthetic 20,000 modules (TS) | 0.161 s / 155 MB | 0.769 s / 371 MB | 0.743 s / 355 MB | 4.8x |
| synthetic 20,000 modules (TS, `--production`) | 0.161 s / 147 MB | 1.309 s / 504 MB | 1.201 s / 532 MB | 8.1x |

### Circular dependencies (JavaScript)

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.0.0**: `architecture --only-rules cycles -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- Sanity check at 1,000 modules: oxcruise reported 65 cycles, Fallow reported 70 cycles.

| target | oxcruise (cold) | Fallow 4.0.0 (cold `--no-cache`) | Fallow 4.0.0 (warm cache) | speedup (vs cold) |
| --- | --- | --- | --- | --- |
| synthetic 1,000 modules (JS) | 0.011 s / 19 MB | 0.032 s / 46 MB | 0.045 s / 42 MB | 3.0x |
| synthetic 5,000 modules (JS) | 0.041 s / 48 MB | 0.105 s / 89 MB | 0.133 s / 83 MB | 2.5x |
| synthetic 20,000 modules (JS) | 0.150 s / 97 MB | 0.457 s / 225 MB | 0.466 s / 216 MB | 3.0x |

- oxcruise is 3.1–8.1x faster than Fallow on TS dead-code checks, 2.5–3.0x faster on JS circular
  dependencies, and uses 1.9–3.4x less peak memory across all sizes.

## Micro benchmarks (`cargo bench --workspace`, criterion)

| benchmark | time |
| --- | --- |
| extract one TS file, 10 imports (6 KB) | 25.2 µs (~238 MiB/s) |
| extract one TS file, 100 imports (60 KB) | 259 µs (~236 MiB/s) |
| extract one TS file, 400 imports (250 KB) | 1.40 ms (~177 MiB/s) |
| extract one MDX file, 20 imports | 6.06 µs (~438 MiB/s) |
| extract one MDX file, prose only | 1.57 µs (~1.44 GiB/s) |
| extract one MDX file, mixed prose + ESM | 8.84 µs (~263 MiB/s) |
| freeze a 50k-module / ~300k-edge graph (sort + CSR) | 3.96 ms |
| Tarjan SCC, same graph | 1.73 ms |
| BFS reachability from one module | 639 µs |
| shortest cycle for **every** cyclic edge, same graph (parallel, `oxcruise_graph` primitive) | 52.2 ms (51.3–53.6 ms) |
| `circular-dependencies` rule on the same graph, default `maxCyclesPerComponent` (100) | 3.31 ms |
| `circular-dependencies` rule on the same graph, `maxCyclesPerComponent: 0` (no limit) | 251 ms (248–254 ms) |
| export usage (`unused-exports` analysis) on a 50k-module graph with re-exports | 15.5 ms |
| file tree of a 50k-module graph | 2.16 ms |
| `folder-structure`, `require` and `allow` with a capture | 10.3 ms |
| `folder-structure`, a glob that matches every file | 5.44 ms |
| `visibility` with `folders` | 1.54 ms |
| `circular-dependencies` with `folders` | 5.95 ms |

The shortest-cycle row and the two `circular-dependencies` rows use a deliberately pathological
graph: random edges place nearly every module in one giant strongly connected component, so ~300k
breadth-first searches run without a limit. Real dependency graphs have small components. The rule
searches at most `maxCyclesPerComponent` dependencies per component, keeping its cost bounded even
on adversarial graphs (`cargo bench -p oxcruise_rules`); the rule rows include the whole engine run,
not just the searches.
