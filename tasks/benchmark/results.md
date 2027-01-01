# Benchmark results

Measured 2027-01-01 on an 11-core Apple M3 Pro (macOS), oxcruise built with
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
  findings (3,835 in `--production`), and Knip reported 2,260 issues (2,065 in `--production`).

| target | oxcruise (cold) | Fallow 4.2.0 (cold `--no-cache`) | Fallow 4.2.0 (warm cache) | Knip 6.59.0 | speedup vs Fallow (cold) | speedup vs Knip |
| --- | --- | --- | --- | --- | --- | --- |
| twenty (v2.9.0) | 0.26 s / 250 MB | 1.26 s / 541 MB | 1.04 s / 540 MB | 2.85 s / 667 MB | 4.9x | 11.1x |
| twenty (v2.9.0, `--production`) | 0.28 s / 261 MB | 1.99 s / 717 MB | 1.26 s / 759 MB | 2.59 s / 469 MB | 7.2x | 9.4x |

### Circular dependencies

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.2.0**: `architecture --only-rules cycles -f json -q`, cold (`--no-cache`) and warm cache.
- **dependency-cruiser 18.9.1**: `no-circular` (`tsPreCompilationDeps: false`, `tsconfig.base.json`), JSON output.
- Sanity check: oxcruise reported 173 cycles (20,437 modules), Fallow reported 98 cycles, and
  dependency-cruiser reported 4 violations (29,515 modules).

| target | oxcruise (cold) | Fallow 4.2.0 (cold `--no-cache`) | Fallow 4.2.0 (warm cache) | dependency-cruiser 18.9.1 | speedup vs Fallow (cold) | speedup vs depcruise |
| --- | --- | --- | --- | --- | --- | --- |
| twenty (v2.9.0) | 0.24 s / 229 MB | 1.21 s / 543 MB | 0.99 s / 532 MB | 43.61 s / 1594 MB | 5.1x | 185.4x |

- On `twentyhq/twenty` (`v2.9.0`), oxcruise is 4.9–7.2x faster than cold Fallow (4.0–4.5x faster
  than warm Fallow), 9.4–11.1x faster than Knip, and 185x faster than dependency-cruiser, while using
  1.8–7.0x less peak memory.

## vs dependency-cruiser (`node tasks/benchmark/dependency-cruiser.mjs`)

Same rule for both tools (`circular-dependencies` / `no-circular`, runtime cycles only), same
entries, JSON output discarded, best of 3 runs unless noted. The synthetic JS repositories are
mostly acyclic like real code (~6 imports per module, ~1 in 200 pointing back up to close a cycle).

| target | oxcruise (time / peak RSS) | dependency-cruiser 18.9.1 | speedup |
| --- | --- | --- | --- |
| synthetic 1,000 modules (JS) | 0.01 s / 19 MB | 0.51 s / 191 MB | 35x |
| synthetic 5,000 modules (JS) | 0.05 s / 48 MB | 1.26 s / 380 MB | 28x |
| synthetic 20,000 modules (JS) | 0.17 s / 103 MB | 4.11 s / 1011 MB | 24x |
| synthetic 50,000 modules (JS, 1 run) | 0.52 s / 203 MB | not run | |
| synthetic 100,000 modules (JS, 1 run) | 1.19 s / 353 MB | not run | |

- oxcruise is 24–35x faster than dependency-cruiser 18.9.1 across 1k–20k modules and uses 8–10x less
  peak memory.
- At 50k–100k modules, oxcruise completes in 0.52–1.19 s with 203–353 MB peak RSS.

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
| synthetic 1,000 modules (TS) | 0.02 s / 25 MB | 0.27 s / 117 MB | 18x |
| synthetic 1,000 modules (TS, `--production`) | 0.02 s / 26 MB | 0.27 s / 118 MB | 17x |
| synthetic 5,000 modules (TS) | 0.05 s / 64 MB | 0.54 s / 221 MB | 12x |
| synthetic 5,000 modules (TS, `--production`) | 0.04 s / 63 MB | 0.54 s / 222 MB | 12x |
| synthetic 20,000 modules (TS) | 0.16 s / 147 MB | 1.61 s / 517 MB | 10x |
| synthetic 20,000 modules (TS, `--production`) | 0.16 s / 154 MB | 1.61 s / 518 MB | 10x |

- oxcruise is 10–18x faster than Knip across 1k–20k TypeScript modules and uses 3.4–4.7x less peak memory.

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
| synthetic 1,000 modules (TS) | 0.012 s / 26 MB | 0.043 s / 57 MB | 0.053 s / 52 MB | 3.7x |
| synthetic 1,000 modules (TS, `--production`) | 0.012 s / 26 MB | 0.053 s / 63 MB | 0.063 s / 60 MB | 4.4x |
| synthetic 5,000 modules (TS) | 0.044 s / 62 MB | 0.161 s / 135 MB | 0.180 s / 118 MB | 3.7x |
| synthetic 5,000 modules (TS, `--production`) | 0.038 s / 64 MB | 0.211 s / 157 MB | 0.200 s / 148 MB | 5.6x |
| synthetic 20,000 modules (TS) | 0.152 s / 144 MB | 0.737 s / 366 MB | 0.728 s / 341 MB | 4.8x |
| synthetic 20,000 modules (TS, `--production`) | 0.148 s / 146 MB | 0.956 s / 446 MB | 0.890 s / 470 MB | 6.4x |

### Circular dependencies (JavaScript)

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.2.0**: `architecture --only-rules cycles -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- Sanity check at 1,000 modules: oxcruise reported 65 cycles, Fallow reported 70 cycles.

| target | oxcruise (cold) | Fallow 4.2.0 (cold `--no-cache`) | Fallow 4.2.0 (warm cache) | speedup (vs cold) |
| --- | --- | --- | --- | --- |
| synthetic 1,000 modules (JS) | 0.010 s / 19 MB | 0.031 s / 46 MB | 0.043 s / 42 MB | 3.1x |
| synthetic 5,000 modules (JS) | 0.041 s / 48 MB | 0.104 s / 88 MB | 0.127 s / 84 MB | 2.5x |
| synthetic 20,000 modules (JS) | 0.140 s / 98 MB | 0.439 s / 239 MB | 0.468 s / 214 MB | 3.1x |

- oxcruise is 3.7–6.4x faster than Fallow on TS dead-code checks, 2.5–3.1x faster on JS circular
  dependencies, and uses 1.8–3.1x less peak memory across all sizes.

## Micro benchmarks (`cargo bench --workspace`, criterion)

| benchmark | time |
| --- | --- |
| extract one TS file, 10 imports (6 KB) | 26.0 µs (~231 MiB/s) |
| extract one TS file, 100 imports (60 KB) | 278 µs (~220 MiB/s) |
| extract one TS file, 400 imports (250 KB) | 1.47 ms (~167 MiB/s) |
| extract one MDX file, 20 imports | 5.43 µs (~489 MiB/s) |
| extract one MDX file, prose only | 1.11 µs (~2.03 GiB/s) |
| extract one MDX file, mixed prose + ESM | 8.53 µs (~273 MiB/s) |
| freeze a 50k-module / ~300k-edge graph (sort + CSR) | 3.68 ms |
| Tarjan SCC, same graph | 1.48 ms |
| BFS reachability from one module | 557 µs |
| shortest cycle for **every** cyclic edge, same graph (parallel, `oxcruise_graph` primitive) | 34.3 ms (34.0–34.7 ms) |
| `circular-dependencies` rule on the same graph, default `maxCyclesPerComponent` (100) | 2.93 ms |
| `circular-dependencies` rule on the same graph, `maxCyclesPerComponent: 0` (no limit) | 82.5 ms (82.0–82.9 ms) |
| export usage (`unused-exports` analysis) on a 50k-module graph with re-exports | 9.95 ms |
| file tree of a 50k-module graph | 1.67 ms |
| `folder-structure`, `require` and `allow` with a capture | 2.40 ms |
| `folder-structure`, a glob that matches every file | 2.16 ms |
| `visibility` with `folders` | 897 µs |
| `circular-dependencies` with `folders` | 2.35 ms |

The shortest-cycle row and the two `circular-dependencies` rows use a deliberately pathological
graph: random edges place nearly every module in one giant strongly connected component, so ~300k
breadth-first searches run without a limit. Real dependency graphs have small components. The rule
searches at most `maxCyclesPerComponent` dependencies per component, keeping its cost bounded even
on adversarial graphs (`cargo bench -p oxcruise_rules`); the rule rows include the whole engine run,
not just the searches.
