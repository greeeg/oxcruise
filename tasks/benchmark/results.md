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
| twenty (v2.9.0) | 0.26 s / 225 MB | 1.09 s / 490 MB | 0.96 s / 467 MB | 2.68 s / 669 MB | 4.2x | 10.3x |
| twenty (v2.9.0, `--production`) | 0.26 s / 220 MB | 1.66 s / 658 MB | 1.22 s / 633 MB | 2.48 s / 635 MB | 6.3x | 9.4x |

### Circular dependencies

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.3.0**: `architecture --only-rules cycles -f json -q`, cold (`--no-cache`) and warm cache.
- **dependency-cruiser 18.9.1**: `no-circular` (`tsPreCompilationDeps: false`, `tsconfig.base.json`), JSON output.
- Sanity check: oxcruise reported 173 cycles (20,437 modules), Fallow reported 98 cycles, and
  dependency-cruiser reported 4 violations (29,515 modules).

| target | oxcruise (cold) | Fallow 4.3.0 (cold `--no-cache`) | Fallow 4.3.0 (warm cache) | dependency-cruiser 18.9.1 | speedup vs Fallow (cold) | speedup vs depcruise |
| --- | --- | --- | --- | --- | --- | --- |
| twenty (v2.9.0) | 0.24 s / 173 MB | 1.07 s / 498 MB | 0.95 s / 460 MB | 43.61 s / 1594 MB | 4.5x | 185.4x |

- On `twentyhq/twenty` (`v2.9.0`), oxcruise is 4.2–6.3x faster than cold Fallow 4.3.0 (3.7–4.7x faster
  than warm Fallow), 9.4–10.3x faster than Knip, and 185x faster than dependency-cruiser, while using
  2.2–9.2x less peak memory.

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
| synthetic 1,000 modules (TS) | 0.02 s / 27 MB | 0.26 s / 138 MB | 17x |
| synthetic 1,000 modules (TS, `--production`) | 0.02 s / 27 MB | 0.26 s / 140 MB | 17x |
| synthetic 5,000 modules (TS) | 0.04 s / 60 MB | 0.55 s / 327 MB | 12x |
| synthetic 5,000 modules (TS, `--production`) | 0.04 s / 61 MB | 0.52 s / 323 MB | 12x |
| synthetic 20,000 modules (TS) | 0.16 s / 123 MB | 1.55 s / 635 MB | 10x |
| synthetic 20,000 modules (TS, `--production`) | 0.16 s / 123 MB | 1.52 s / 648 MB | 10x |

- oxcruise is 10–17x faster than Knip across 1k–20k TypeScript modules and uses 5.1–5.5x less peak memory.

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
| synthetic 1,000 modules (TS) | 0.013 s / 25 MB | 0.046 s / 59 MB | 0.057 s / 52 MB | 3.4x |
| synthetic 1,000 modules (TS, `--production`) | 0.012 s / 26 MB | 0.052 s / 65 MB | 0.064 s / 59 MB | 4.2x |
| synthetic 5,000 modules (TS) | 0.040 s / 57 MB | 0.164 s / 125 MB | 0.207 s / 112 MB | 4.1x |
| synthetic 5,000 modules (TS, `--production`) | 0.038 s / 58 MB | 0.212 s / 148 MB | 0.206 s / 143 MB | 5.6x |
| synthetic 20,000 modules (TS) | 0.152 s / 116 MB | 0.792 s / 335 MB | 0.790 s / 320 MB | 5.2x |
| synthetic 20,000 modules (TS, `--production`) | 0.151 s / 122 MB | 0.969 s / 434 MB | 0.975 s / 439 MB | 6.4x |

### Circular dependencies (JavaScript)

- **oxcruise**: `circular-dependencies`, `-f json`.
- **Fallow 4.3.0**: `architecture --only-rules cycles -f json -q`, measured both cold (`--no-cache`) and with a warm cache.
- Sanity check at 1,000 modules: oxcruise reported 65 cycles, Fallow reported 70 cycles.

| target | oxcruise (cold) | Fallow 4.3.0 (cold `--no-cache`) | Fallow 4.3.0 (warm cache) | speedup (vs cold) |
| --- | --- | --- | --- | --- |
| synthetic 1,000 modules (JS) | 0.010 s / 20 MB | 0.032 s / 50 MB | 0.045 s / 44 MB | 3.0x |
| synthetic 5,000 modules (JS) | 0.036 s / 46 MB | 0.100 s / 87 MB | 0.127 s / 77 MB | 2.8x |
| synthetic 20,000 modules (JS) | 0.140 s / 90 MB | 0.478 s / 209 MB | 0.551 s / 196 MB | 3.4x |

- oxcruise is 3.4–6.4x faster than Fallow on TS dead-code checks, 2.8–3.4x faster on JS circular
  dependencies, and uses 1.9–3.6x less peak memory across all sizes.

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
