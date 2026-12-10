# Benchmarks

Three suites:

* **vs dependency-cruiser** (`dependency-cruiser.mjs`): wall time and peak memory of oxcruise vs
  dependency-cruiser on deterministic synthetic JS repositories (`generate.mjs`).
* **vs Knip** (`knip.mjs`): wall time and peak memory of oxcruise vs Knip on deterministic synthetic
  TypeScript dead-code repositories (`generate.mjs --ts --unused`), in normal and `--production`
  modes.
* **Micro** (`cargo bench --workspace`): criterion benchmarks for single-file TS/MDX extraction
  (`crates/oxcruise_extract/benches`), graph analyses (`crates/oxcruise_graph/benches`), and rule
  execution (`crates/oxcruise_rules/benches`).

```sh
cargo build --release -p oxcruise

# vs dependency-cruiser (uses tasks/conformance/node_modules/dependency-cruiser)
node tasks/benchmark/dependency-cruiser.mjs                        # sizes 1000,5000,20000, best of 3
node tasks/benchmark/dependency-cruiser.mjs --sizes 50000,100000 --runs 1 --skip-depcruise

# vs Knip (installs knip into isolated tasks/benchmark/node_modules)
npm install --prefix tasks/benchmark
node tasks/benchmark/knip.mjs                                      # sizes 1000,5000,20000, normal + --production

# Micro benchmarks
cargo bench --workspace
```

Results from the last run are in [results.md](results.md).
