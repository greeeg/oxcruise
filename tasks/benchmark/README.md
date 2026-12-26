# Benchmarks

Five suites:

* **Real-world monorepo** (`real-world.mjs`): wall time and peak memory of oxcruise vs Knip,
  dependency-cruiser, and Fallow on a pinned shallow clone of
  [`twentyhq/twenty`](https://github.com/twentyhq/twenty) (`real-world/target.json`), covering both
  dead code (normal and `--production`) and circular dependencies.
* **vs dependency-cruiser** (`dependency-cruiser.mjs`): wall time and peak memory of oxcruise vs
  dependency-cruiser on deterministic synthetic JS repositories (`generate.mjs`).
* **vs Knip** (`knip.mjs`): wall time and peak memory of oxcruise vs Knip on deterministic synthetic
  TypeScript dead-code repositories (`generate.mjs --ts --unused`), in normal and `--production`
  modes.
* **vs Fallow** (`fallow.mjs`): wall time and peak memory of oxcruise vs Fallow on both synthetic
  TypeScript dead-code repositories (normal and `--production`) and synthetic JS circular-dependency
  repositories, comparing cold (`--no-cache`) and warm cache runs.
* **Micro** (`cargo bench --workspace`): criterion benchmarks for single-file TS/MDX extraction
  (`crates/oxcruise_extract/benches`), graph analyses (`crates/oxcruise_graph/benches`), and rule
  execution (`crates/oxcruise_rules/benches`).

```sh
cargo build --release -p oxcruise

# Install competitor tools (dependency-cruiser, knip, fallow, typescript) into tasks/benchmark/node_modules
npm install --prefix tasks/benchmark

# Real-world monorepo (auto-clones pinned commit into git-ignored tasks/benchmark/.cache/twenty)
node tasks/benchmark/real-world.mjs                                # both suites, best of 3
node tasks/benchmark/real-world.mjs --suite dead-code --runs 3     # dead-code only
node tasks/benchmark/real-world.mjs --suite cycles --runs 3        # circular dependencies only
node tasks/benchmark/real-world.mjs --setup --force                # re-fetch after bumping real-world/target.json

# vs dependency-cruiser (uses tasks/conformance/node_modules/dependency-cruiser)
node tasks/benchmark/dependency-cruiser.mjs                        # sizes 1000,5000,20000, best of 3
node tasks/benchmark/dependency-cruiser.mjs --sizes 50000,100000 --runs 1 --skip-depcruise

# vs Knip / Fallow (synthetic)
node tasks/benchmark/knip.mjs                                      # sizes 1000,5000,20000, normal + --production
node tasks/benchmark/fallow.mjs                                    # sizes 1000,5000,20000, dead-code + cycles

# Micro benchmarks
cargo bench --workspace
```

### Maintaining the real-world benchmark

* `real-world/target.json` pins the upstream repository URL, release tag, and exact 40-character
  commit SHA.
* `real-world/configs/` holds the tracked configuration files for oxcruise, Knip, Fallow, and
  dependency-cruiser, aligned to exclude the same non-workspace and build directories.
* `tasks/benchmark/.cache/` is git-ignored and holds the shallow checkout. To update to a newer
  upstream release, bump `ref` and `commit` in `real-world/target.json` and run
  `node tasks/benchmark/real-world.mjs --setup --force`.

Results from the last run are in [results.md](results.md).
