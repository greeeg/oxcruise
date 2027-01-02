# Benchmark results

Measured 2027-01-02 on an 11-core Apple M3 Pro (macOS), oxcruise built with
`cargo build --release -p oxcruise` (thin LTO), dependency-cruiser 18.9.1, Knip 6.59.0, and Fallow 4.3.0.
One machine, one day: treat the shape of the numbers, not the individual digits, as the result.

## Real-world monorepo (`node tasks/benchmark/real-world.mjs`)

Pinned shallow clone of [`twentyhq/twenty`](https://github.com/twentyhq/twenty) `v2.9.0`
(`b53f1832`, 20,437 modules across 19 TypeScript workspaces, without `node_modules` installed).
All four tools use tracked configs in [real-world/configs](real-world/configs) aligned to exclude
`packages/twenty-apps/**` and build directories, best of 3 runs, JSON output discarded.

### Dead code

- **oxcruise**: `unused-modules`, `unused-exports`, `unused-packages` (all 4 sections), `-f json`.
- **Fallow 4.3.0**: `dead-code -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- **Knip 6.59.0**: `--no-progress --reporter json --include files,dependencies,exports,types,duplicates,enumMembers,namespaceMembers`
  (with JS/TS tool-config plugins that require uninstalled `node_modules` disabled in `configs/knip.json`).
- Sanity check: oxcruise reported 7,040 violations (7,196 in `--production`), Fallow reported 3,715
  findings (3,834 in `--production`), and Knip reported 2,260 issues (2,065 in `--production`).

| target | oxcruise (cold) | Fallow 4.3.0 (cold `--no-cache`) | Fallow 4.3.0 (warm cache) | Knip 6.59.0 | speedup vs Fallow (cold) | speedup vs Knip |
| --- | --- | --- | --- | --- | --- | --- |
| twenty (v2.9.0) | 0.28 s / 208 MB | 1.15 s / 486 MB | 1.06 s / 464 MB | 3.00 s / 677 MB | 4.1x | 10.6x |
| twenty (v2.9.0, `--production`) | 0.27 s / 209 MB | 1.65 s / 660 MB | 1.26 s / 636 MB | 2.43 s / 621 MB | 6.2x | 9.1x |

### Circular dependencies

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.3.0**: `architecture --only-rules cycles -f json -q`, cold (`--no-cache`) and warm cache.
- **dependency-cruiser 18.9.1**: `no-circular` (`tsPreCompilationDeps: false`, `tsconfig.base.json`), JSON output.
- Sanity check: oxcruise reported 173 cycles (20,437 modules), Fallow reported 98 cycles, and
  dependency-cruiser reported 4 violations (29,329 modules).

| target | oxcruise (cold) | Fallow 4.3.0 (cold `--no-cache`) | Fallow 4.3.0 (warm cache) | dependency-cruiser 18.9.1 | speedup vs Fallow (cold) | speedup vs depcruise |
| --- | --- | --- | --- | --- | --- | --- |
| twenty (v2.9.0) | 0.24 s / 176 MB | 1.05 s / 483 MB | 0.99 s / 464 MB | 34.17 s / 1775 MB | 4.4x | 141.2x |

- On `twentyhq/twenty` (`v2.9.0`), oxcruise is 4.1–6.2x faster than cold Fallow 4.3.0 (3.8–4.7x faster
  than warm Fallow), 9.1–10.6x faster than Knip, and 141x faster than dependency-cruiser, while using
  2.2–10.1x less peak memory.

## vs dependency-cruiser (`node tasks/benchmark/dependency-cruiser.mjs`)

Same rule for both tools (`circular-dependencies` / `no-circular`, runtime cycles only), same
entries, JSON output discarded, best of 3 runs unless noted. The synthetic JS repositories are
mostly acyclic like real code (~6 imports per module, ~1 in 200 pointing back up to close a cycle).

| target | oxcruise (time / peak RSS) | dependency-cruiser 18.9.1 | speedup |
| --- | --- | --- | --- |
| synthetic 1,000 modules (JS) | 0.02 s / 20 MB | 0.51 s / 191 MB | 33x |
| synthetic 5,000 modules (JS) | 0.05 s / 48 MB | 1.26 s / 381 MB | 27x |
| synthetic 20,000 modules (JS) | 0.18 s / 91 MB | 4.12 s / 1014 MB | 23x |
| synthetic 50,000 modules (JS, 1 run) | 0.53 s / 176 MB | not run | |
| synthetic 100,000 modules (JS, 1 run) | 1.19 s / 313 MB | not run | |

- oxcruise is 23–33x faster than dependency-cruiser 18.9.1 across 1k–20k modules and uses 8–11x less
  peak memory.
- At 50k–100k modules, oxcruise completes in 0.53–1.19 s with 176–313 MB peak RSS.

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
| synthetic 1,000 modules (TS) | 0.02 s / 26 MB | 0.27 s / 117 MB | 16x |
| synthetic 1,000 modules (TS, `--production`) | 0.01 s / 25 MB | 0.27 s / 117 MB | 18x |
| synthetic 5,000 modules (TS) | 0.05 s / 61 MB | 0.56 s / 222 MB | 12x |
| synthetic 5,000 modules (TS, `--production`) | 0.04 s / 58 MB | 0.55 s / 222 MB | 12x |
| synthetic 20,000 modules (TS) | 0.16 s / 124 MB | 1.63 s / 517 MB | 10x |
| synthetic 20,000 modules (TS, `--production`) | 0.16 s / 124 MB | 1.58 s / 509 MB | 10x |

- oxcruise is 10–18x faster than Knip across 1k–20k TypeScript modules and uses 3.6–4.7x less peak memory.

## vs Fallow (`node tasks/benchmark/fallow.mjs`)

Direct runs of native `target/release/oxcruise` vs native `fallow 4.3.0` (`@fallow-cli/darwin-arm64/fallow`)
on the same synthetic repositories, best of 3 runs, JSON output discarded.

### Dead code (TypeScript)

- **oxcruise**: `unused-modules`, `unused-exports`, `unused-packages` (all 4 sections), `-f json`.
- **Fallow 4.3.0**: `dead-code -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- Sanity check at 1,000 modules: oxcruise reported 1,318 violations (1,365 in `--production`), Fallow
  reported 1,317 findings (1,365 in `--production`).

| target | oxcruise (cold) | Fallow 4.3.0 (cold `--no-cache`) | Fallow 4.3.0 (warm cache) | speedup (vs cold) |
| --- | --- | --- | --- | --- |
| synthetic 1,000 modules (TS) | 0.013 s / 25 MB | 0.043 s / 58 MB | 0.054 s / 52 MB | 3.4x |
| synthetic 1,000 modules (TS, `--production`) | 0.012 s / 26 MB | 0.054 s / 64 MB | 0.063 s / 59 MB | 4.5x |
| synthetic 5,000 modules (TS) | 0.041 s / 60 MB | 0.167 s / 126 MB | 0.178 s / 110 MB | 4.1x |
| synthetic 5,000 modules (TS, `--production`) | 0.038 s / 57 MB | 0.209 s / 146 MB | 0.196 s / 138 MB | 5.5x |
| synthetic 20,000 modules (TS) | 0.154 s / 118 MB | 0.741 s / 333 MB | 0.736 s / 321 MB | 4.8x |
| synthetic 20,000 modules (TS, `--production`) | 0.148 s / 121 MB | 0.951 s / 441 MB | 0.875 s / 436 MB | 6.4x |

### Circular dependencies (JavaScript)

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.3.0**: `architecture --only-rules cycles -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- Sanity check at 1,000 modules: oxcruise reported 65 cycles, Fallow reported 70 cycles.

| target | oxcruise (cold) | Fallow 4.3.0 (cold `--no-cache`) | Fallow 4.3.0 (warm cache) | speedup (vs cold) |
| --- | --- | --- | --- | --- |
| synthetic 1,000 modules (JS) | 0.010 s / 20 MB | 0.032 s / 49 MB | 0.042 s / 43 MB | 3.2x |
| synthetic 5,000 modules (JS) | 0.042 s / 47 MB | 0.098 s / 86 MB | 0.114 s / 79 MB | 2.4x |
| synthetic 20,000 modules (JS) | 0.140 s / 87 MB | 0.447 s / 208 MB | 0.467 s / 192 MB | 3.2x |

- oxcruise is 3.4–6.4x faster than Fallow on TS dead-code checks, 2.4–3.2x faster on JS circular
  dependencies, and uses 1.8–3.6x less peak memory across all sizes.

## Micro benchmarks (`cargo bench --workspace`, criterion)

| benchmark | time |
| --- | --- |
| extract one TS file, 10 imports (6 KB) | 26.4 µs (~227 MiB/s) |
| extract one TS file, 100 imports (60 KB) | 282 µs (~216 MiB/s) |
| extract one TS file, 400 imports (250 KB) | 1.49 ms (~165 MiB/s) |
| extract one MDX file, 20 imports | 5.40 µs (~492 MiB/s) |
| extract one MDX file, prose only | 1.19 µs (~1.90 GiB/s) |
| extract one MDX file, mixed prose + ESM | 8.40 µs (~277 MiB/s) |
| freeze a 50k-module / ~300k-edge graph (sort + CSR) | 3.67 ms |
| Tarjan SCC, same graph | 1.47 ms |
| BFS reachability from one module | 544 µs |
| shortest cycle for **every** cyclic edge, same graph (parallel, `oxcruise_graph` primitive) | 34.3 ms (33.9–34.8 ms) |
| `circular-dependencies` rule on the same graph, default `maxCyclesPerComponent` (100) | 2.91 ms |
| `circular-dependencies` rule on the same graph, `maxCyclesPerComponent: 0` (no limit) | 80.8 ms (80.3–81.8 ms) |
| export usage (`unused-exports` analysis) on a 50k-module graph with re-exports | 9.72 ms |
| file tree of a 50k-module graph | 1.66 ms |
| `folder-structure`, `require` and `allow` with a capture | 2.43 ms |
| `folder-structure`, a glob that matches every file | 2.14 ms |
| `visibility` with `folders` | 901 µs |
| `circular-dependencies` with `folders` | 2.33 ms |

The shortest-cycle row and the two `circular-dependencies` rows use a deliberately pathological
graph: random edges place nearly every module in one giant strongly connected component, so ~300k
breadth-first searches run without a limit. Real dependency graphs have small components. The rule
searches at most `maxCyclesPerComponent` dependencies per component, keeping its cost bounded even
on adversarial graphs (`cargo bench -p oxcruise_rules`); the rule rows include the whole engine run,
not just the searches.
