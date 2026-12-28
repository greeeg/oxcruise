# Benchmark results

Measured 2026-12-28 on an 11-core Apple M3 Pro (macOS), oxcruise built with
`cargo build --release -p oxcruise` (thin LTO), dependency-cruiser 18.9.1, Knip 6.59.0, and Fallow 4.1.0.
One machine, one day: treat the shape of the numbers, not the individual digits, as the result.

## Real-world monorepo (`node tasks/benchmark/real-world.mjs`)

Pinned shallow clone of [`twentyhq/twenty`](https://github.com/twentyhq/twenty) `v2.9.0`
(`b53f1832`, 20,437 modules across 19 TypeScript workspaces, without `node_modules` installed).
All four tools use tracked configs in [real-world/configs](real-world/configs) aligned to exclude
`packages/twenty-apps/**` and build directories, best of 3 runs, JSON output discarded.

### Dead code

- **oxcruise**: `unused-modules`, `unused-exports`, `unused-packages` (all 4 sections), `-f json`.
- **Fallow 4.1.0**: `dead-code -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- **Knip 6.59.0**: `--no-progress --reporter json --include files,dependencies,exports,types,duplicates,enumMembers,namespaceMembers`
  (with JS/TS tool-config plugins that require uninstalled `node_modules` disabled in `configs/knip.json`).
- Sanity check: oxcruise reported 7,062 violations (7,199 in `--production`), Fallow reported 3,695
  findings (3,836 in `--production`), and Knip reported 2,262 issues (2,065 in `--production`).

| target | oxcruise (cold) | Fallow 4.1.0 (cold `--no-cache`) | Fallow 4.1.0 (warm cache) | Knip 6.59.0 | speedup vs Fallow (cold) | speedup vs Knip |
| --- | --- | --- | --- | --- | --- | --- |
| twenty (v2.9.0) | 0.39 s / 264 MB | 1.21 s / 531 MB | 0.99 s / 541 MB | 2.59 s / 868 MB | 3.1x | 6.7x |
| twenty (v2.9.0, `--production`) | 0.39 s / 289 MB | 2.42 s / 806 MB | 2.01 s / 878 MB | 2.47 s / 599 MB | 6.1x | 6.3x |

### Circular dependencies

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.1.0**: `architecture --only-rules cycles -f json -q`, cold (`--no-cache`) and warm cache.
- **dependency-cruiser 18.9.1**: `no-circular` (`tsPreCompilationDeps: false`, `tsconfig.base.json`), JSON output.
- Sanity check: oxcruise reported 173 cycles (20,437 modules), Fallow reported 98 cycles, and
  dependency-cruiser reported 4 violations (29,329 modules).

| target | oxcruise (cold) | Fallow 4.1.0 (cold `--no-cache`) | Fallow 4.1.0 (warm cache) | dependency-cruiser 18.9.1 | speedup vs Fallow (cold) | speedup vs depcruise |
| --- | --- | --- | --- | --- | --- | --- |
| twenty (v2.9.0) | 0.34 s / 228 MB | 1.22 s / 536 MB | 0.99 s / 523 MB | 51.30 s / 1592 MB | 3.6x | 150.9x |

- On `twentyhq/twenty` (`v2.9.0`), oxcruise is 3.1–6.1x faster than cold Fallow (2.5–5.2x faster
  than warm Fallow), 6.3–6.7x faster than Knip, and 150x faster than dependency-cruiser, while using
  2.0–7.0x less peak memory.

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
- **Knip 6.59.0**: `--no-progress --reporter json --include files,dependencies,exports,types,duplicates,enumMembers,namespaceMembers`.
- Sanity check at 1,000 modules: oxcruise reported 1,318 violations (1,365 in `--production`), Knip
  reported 1,267 issues (1,315 in `--production`).

Best of 3 runs, JSON output discarded:

| target | oxcruise (time / peak RSS) | Knip 6.59.0 | speedup |
| --- | --- | --- | --- |
| synthetic 1,000 modules (TS) | 0.02 s / 26 MB | 0.26 s / 117 MB | 17x |
| synthetic 1,000 modules (TS, `--production`) | 0.02 s / 27 MB | 0.26 s / 117 MB | 16x |
| synthetic 5,000 modules (TS) | 0.04 s / 63 MB | 0.54 s / 220 MB | 12x |
| synthetic 5,000 modules (TS, `--production`) | 0.05 s / 63 MB | 0.53 s / 222 MB | 12x |
| synthetic 20,000 modules (TS) | 0.18 s / 148 MB | 1.65 s / 521 MB | 9x |
| synthetic 20,000 modules (TS, `--production`) | 0.17 s / 150 MB | 1.66 s / 520 MB | 10x |

- oxcruise is 9–17x faster than Knip across 1k–20k TypeScript modules and uses 3.5–4.5x less peak memory.

## vs Fallow (`node tasks/benchmark/fallow.mjs`)

Direct runs of native `target/release/oxcruise` vs native `fallow 4.1.0` (`@fallow-cli/darwin-arm64/fallow`)
on the same synthetic repositories, best of 3 runs, JSON output discarded.

### Dead code (TypeScript)

- **oxcruise**: `unused-modules`, `unused-exports`, `unused-packages` (all 4 sections), `-f json`.
- **Fallow 4.1.0**: `dead-code -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- Sanity check at 1,000 modules: oxcruise reported 1,318 violations (1,365 in `--production`), Fallow
  reported 1,317 findings (1,365 in `--production`).

| target | oxcruise (cold) | Fallow 4.1.0 (cold `--no-cache`) | Fallow 4.1.0 (warm cache) | speedup (vs cold) |
| --- | --- | --- | --- | --- |
| synthetic 1,000 modules (TS) | 0.012 s / 26 MB | 0.044 s / 56 MB | 0.055 s / 50 MB | 3.5x |
| synthetic 1,000 modules (TS, `--production`) | 0.012 s / 27 MB | 0.069 s / 65 MB | 0.092 s / 63 MB | 5.5x |
| synthetic 5,000 modules (TS) | 0.047 s / 63 MB | 0.161 s / 124 MB | 0.185 s / 121 MB | 3.5x |
| synthetic 5,000 modules (TS, `--production`) | 0.039 s / 63 MB | 0.269 s / 165 MB | 0.275 s / 166 MB | 6.8x |
| synthetic 20,000 modules (TS) | 0.161 s / 145 MB | 0.778 s / 373 MB | 0.779 s / 352 MB | 4.8x |
| synthetic 20,000 modules (TS, `--production`) | 0.184 s / 147 MB | 1.313 s / 516 MB | 1.397 s / 538 MB | 7.1x |

### Circular dependencies (JavaScript)

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.1.0**: `architecture --only-rules cycles -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- Sanity check at 1,000 modules: oxcruise reported 65 cycles, Fallow reported 70 cycles.

| target | oxcruise (cold) | Fallow 4.1.0 (cold `--no-cache`) | Fallow 4.1.0 (warm cache) | speedup (vs cold) |
| --- | --- | --- | --- | --- |
| synthetic 1,000 modules (JS) | 0.010 s / 19 MB | 0.031 s / 47 MB | 0.044 s / 42 MB | 3.0x |
| synthetic 5,000 modules (JS) | 0.036 s / 47 MB | 0.098 s / 87 MB | 0.120 s / 84 MB | 2.7x |
| synthetic 20,000 modules (JS) | 0.144 s / 98 MB | 0.484 s / 220 MB | 0.554 s / 214 MB | 3.4x |

- oxcruise is 3.5–7.1x faster than Fallow on TS dead-code checks, 2.7–3.4x faster on JS circular
  dependencies, and uses 1.9–3.5x less peak memory across all sizes.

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
