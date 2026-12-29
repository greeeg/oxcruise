# Benchmark results

Measured 2026-12-29 on an 11-core Apple M3 Pro (macOS), oxcruise built with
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
| twenty (v2.9.0) | 0.39 s / 276 MB | 1.24 s / 520 MB | 1.04 s / 548 MB | 2.66 s / 706 MB | 3.1x | 6.7x |
| twenty (v2.9.0, `--production`) | 0.40 s / 289 MB | 2.46 s / 826 MB | 1.98 s / 893 MB | 2.45 s / 637 MB | 6.2x | 6.2x |

### Circular dependencies

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.1.0**: `architecture --only-rules cycles -f json -q`, cold (`--no-cache`) and warm cache.
- **dependency-cruiser 18.9.1**: `no-circular` (`tsPreCompilationDeps: false`, `tsconfig.base.json`), JSON output.
- Sanity check: oxcruise reported 173 cycles (20,437 modules), Fallow reported 98 cycles, and
  dependency-cruiser reported 4 violations (29,329 modules).

| target | oxcruise (cold) | Fallow 4.1.0 (cold `--no-cache`) | Fallow 4.1.0 (warm cache) | dependency-cruiser 18.9.1 | speedup vs Fallow (cold) | speedup vs depcruise |
| --- | --- | --- | --- | --- | --- | --- |
| twenty (v2.9.0) | 0.34 s / 230 MB | 1.21 s / 521 MB | 1.00 s / 552 MB | 35.41 s / 1655 MB | 3.6x | 105.3x |

- On `twentyhq/twenty` (`v2.9.0`), oxcruise is 3.1–6.2x faster than cold Fallow (2.7–5.0x faster
  than warm Fallow), 6.2–6.7x faster than Knip, and 105x faster than dependency-cruiser, while using
  1.9–7.2x less peak memory.

## vs dependency-cruiser (`node tasks/benchmark/dependency-cruiser.mjs`)

Same rule for both tools (`circular-dependencies` / `no-circular`, runtime cycles only), same
entries, JSON output discarded, best of 3 runs unless noted. The synthetic JS repositories are
mostly acyclic like real code (~6 imports per module, ~1 in 200 pointing back up to close a cycle).

| target | oxcruise (time / peak RSS) | dependency-cruiser 18.9.1 | speedup |
| --- | --- | --- | --- |
| synthetic 1,000 modules (JS) | 0.01 s / 19 MB | 0.41 s / 149 MB | 30x |
| synthetic 5,000 modules (JS) | 0.05 s / 49 MB | 1.25 s / 336 MB | 28x |
| synthetic 20,000 modules (JS) | 0.20 s / 103 MB | 4.39 s / 969 MB | 22x |
| synthetic 50,000 modules (JS, 1 run) | 0.72 s / 204 MB | not run | |
| synthetic 100,000 modules (JS, 1 run) | 1.82 s / 358 MB | not run | |

- oxcruise is 22–30x faster than dependency-cruiser 18.9.1 across 1k–20k modules and uses 7–9x less
  peak memory.
- At 50k–100k modules, oxcruise completes in 0.72–1.82 s with 204–358 MB peak RSS.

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
| synthetic 1,000 modules (TS) | 0.02 s / 26 MB | 0.30 s / 124 MB | 19x |
| synthetic 1,000 modules (TS, `--production`) | 0.02 s / 27 MB | 0.29 s / 119 MB | 14x |
| synthetic 5,000 modules (TS) | 0.04 s / 63 MB | 0.68 s / 222 MB | 15x |
| synthetic 5,000 modules (TS, `--production`) | 0.05 s / 64 MB | 0.61 s / 222 MB | 13x |
| synthetic 20,000 modules (TS) | 0.24 s / 151 MB | 1.64 s / 526 MB | 7x |
| synthetic 20,000 modules (TS, `--production`) | 0.17 s / 156 MB | 1.61 s / 510 MB | 9x |

- oxcruise is 7–19x faster than Knip across 1k–20k TypeScript modules and uses 3.3–4.8x less peak memory.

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
| synthetic 1,000 modules (TS) | 0.014 s / 26 MB | 0.046 s / 56 MB | 0.064 s / 52 MB | 3.3x |
| synthetic 1,000 modules (TS, `--production`) | 0.017 s / 28 MB | 0.081 s / 68 MB | 0.103 s / 62 MB | 4.8x |
| synthetic 5,000 modules (TS) | 0.047 s / 64 MB | 0.172 s / 127 MB | 0.252 s / 127 MB | 3.7x |
| synthetic 5,000 modules (TS, `--production`) | 0.048 s / 63 MB | 0.310 s / 159 MB | 0.311 s / 164 MB | 6.4x |
| synthetic 20,000 modules (TS) | 0.406 s / 153 MB | 1.145 s / 360 MB | 0.843 s / 344 MB | 2.8x |
| synthetic 20,000 modules (TS, `--production`) | 0.239 s / 146 MB | 1.398 s / 509 MB | 1.347 s / 522 MB | 5.9x |

### Circular dependencies (JavaScript)

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.1.0**: `architecture --only-rules cycles -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- Sanity check at 1,000 modules: oxcruise reported 65 cycles, Fallow reported 70 cycles.

| target | oxcruise (cold) | Fallow 4.1.0 (cold `--no-cache`) | Fallow 4.1.0 (warm cache) | speedup (vs cold) |
| --- | --- | --- | --- | --- |
| synthetic 1,000 modules (JS) | 0.010 s / 19 MB | 0.032 s / 47 MB | 0.044 s / 42 MB | 3.1x |
| synthetic 5,000 modules (JS) | 0.039 s / 47 MB | 0.101 s / 88 MB | 0.127 s / 90 MB | 2.6x |
| synthetic 20,000 modules (JS) | 0.152 s / 100 MB | 0.490 s / 228 MB | 0.540 s / 212 MB | 3.2x |

- oxcruise is 2.8–6.4x faster than Fallow on TS dead-code checks, 2.6–3.2x faster on JS circular
  dependencies, and uses 1.9–3.5x less peak memory across all sizes.

## Micro benchmarks (`cargo bench --workspace`, criterion)

| benchmark | time |
| --- | --- |
| extract one TS file, 10 imports (6 KB) | 29.8 µs (~202 MiB/s) |
| extract one TS file, 100 imports (60 KB) | 315 µs (~194 MiB/s) |
| extract one TS file, 400 imports (250 KB) | 1.51 ms (~164 MiB/s) |
| extract one MDX file, 20 imports | 6.31 µs (~421 MiB/s) |
| extract one MDX file, prose only | 1.59 µs (~1.42 GiB/s) |
| extract one MDX file, mixed prose + ESM | 9.46 µs (~246 MiB/s) |
| freeze a 50k-module / ~300k-edge graph (sort + CSR) | 4.49 ms |
| Tarjan SCC, same graph | 2.02 ms |
| BFS reachability from one module | 954 µs |
| shortest cycle for **every** cyclic edge, same graph (parallel, `oxcruise_graph` primitive) | 120 ms (92.1–150 ms) |
| `circular-dependencies` rule on the same graph, default `maxCyclesPerComponent` (100) | 3.96 ms |
| `circular-dependencies` rule on the same graph, `maxCyclesPerComponent: 0` (no limit) | 263 ms (260–266 ms) |
| export usage (`unused-exports` analysis) on a 50k-module graph with re-exports | 23.3 ms |
| file tree of a 50k-module graph | 2.13 ms |
| `folder-structure`, `require` and `allow` with a capture | 11.7 ms |
| `folder-structure`, a glob that matches every file | 6.69 ms |
| `visibility` with `folders` | 1.52 ms |
| `circular-dependencies` with `folders` | 5.84 ms |

The shortest-cycle row and the two `circular-dependencies` rows use a deliberately pathological
graph: random edges place nearly every module in one giant strongly connected component, so ~300k
breadth-first searches run without a limit. Real dependency graphs have small components. The rule
searches at most `maxCyclesPerComponent` dependencies per component, keeping its cost bounded even
on adversarial graphs (`cargo bench -p oxcruise_rules`); the rule rows include the whole engine run,
not just the searches.
