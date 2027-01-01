set shell := ["bash", "-cu"]

default:
    @just --list

# Everything CI checks: fmt, clippy, oxlint, Rust tests, JS build/typecheck/tests, visualizer, website, dogfooding
ready: fmt-check lint js-lint test oxcruise-node-debug node-test visualizer-check website-typecheck website-lint dogfood

fmt:
    cargo fmt --all
    pnpm exec oxfmt '**/*.{js,mjs,cjs,jsx,ts,mts,cts,tsx}'

fmt-check:
    cargo fmt --all --check
    pnpm exec oxfmt --check '**/*.{js,mjs,cjs,jsx,ts,mts,cts,tsx}'

lint:
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy -p oxcruise --lib --features napi -- -D warnings

js-lint:
    pnpm exec oxlint --deny-warnings
    pnpm -C apps/oxcruise exec tsc -p ../../tasks/conformance/tsconfig.json --noEmit

dogfood:
    cargo run -q -p oxcruise -- --cwd apps/oxcruise
    cargo run -q -p oxcruise -- --cwd apps/visualizer

test:
    cargo test --workspace

# Install JS dependencies (pnpm workspace)
install:
    pnpm install

# regenerate npm/oxcruise/configuration_schema.json from the Rust config types
schema-json:
    cargo run -q -p oxcruise_rules --features ruledocs --example schema > npm/oxcruise/configuration_schema.json

# regenerate the TypeScript config types from the schema, and the DepKinds table
config-ts: schema-json
    pnpm -C apps/oxcruise run config-ts
    cargo run -q -p oxcruise_core --example kinds_ts > apps/oxcruise/src-js/plugins/kinds.generated.ts

# regenerate the graph-buffer fixtures the JS tests decode
js-fixtures:
    UPDATE_FIXTURES=1 cargo test -q -p oxcruise --lib graph_buffer::fixtures

# Build the native addon (debug) and the bundled JS into npm/oxcruise/dist
oxcruise-node-debug:
    pnpm -C apps/oxcruise run build:binding:debug
    pnpm -C apps/oxcruise run build:js

# Release build of the addon and the bundled JS
oxcruise-node:
    pnpm -C apps/oxcruise run build

# Typecheck and run the vitest suites (needs the addon: `just oxcruise-node-debug`)
node-test:
    pnpm -C apps/oxcruise run typecheck
    pnpm -C apps/oxcruise run test

# Build the viewer of `--visualize` into crates/oxcruise_visualize/assets (the built files are committed)
visualizer-build:
    pnpm -C apps/visualizer run build

# Typecheck and test the viewer, rebuild it, and check that the committed assets are current
visualizer-check:
    pnpm -C apps/visualizer run typecheck
    pnpm -C apps/visualizer run test
    pnpm -C apps/visualizer run build
    git diff --exit-code crates/oxcruise_visualize/assets

# Rebuild the viewer on change into apps/visualizer/dev-site, with a monorepo fixture report
visualizer-dev:
    mkdir -p apps/visualizer/dev-site
    cargo run -q -p oxcruise -- --cwd tests/fixtures/monorepo packages --visualize=../../../apps/visualizer/dev-site/report.html
    pnpm -C apps/visualizer exec vite build --mode dev --watch

# Pack the npm packages, install them into a fresh project and run npx oxcruise there
smoke: oxcruise-node-debug
    node tasks/smoke/smoke.mjs

# Diff oxcruise against dependency-cruiser 18.9 (see tasks/conformance/README.md)
conformance:
    cargo build -q -p oxcruise
    node tasks/conformance/run.ts

# Performance comparison and criterion benchmarks (see tasks/benchmark/README.md)
bench:
    cargo bench --workspace

# Real-world monorepo benchmark (oxcruise vs Knip, dependency-cruiser, and Fallow)
bench-real-world:
    cargo build --release -p oxcruise
    node tasks/benchmark/real-world.mjs

# Copy README.md, LICENSE and skills/oxcruise/SKILL.md into npm/oxcruise/ with absolute links (the pre-commit hook does this too)
sync-readme:
    node tasks/npm/sync-readme.mjs

# Generate the rule pages of the website (website/src) from the built-in rule documentation
rule-docs:
    cargo run -q -p oxcruise -- --rules -f json | node tasks/website/rules-md.mjs website/src

# Generate the config reference of the website from the config schema
config-docs:
    node tasks/website/config-md.mjs website/src

# Generate the CLI reference of the website from `oxcruise --help`
cli-docs:
    cargo run -q -p oxcruise -- --help | node tasks/website/cli-md.mjs website/src

# Generate all reference pages of the website
website-gen: rule-docs config-docs cli-docs

# Typecheck the website TypeScript files
website-typecheck:
    pnpm -C website run typecheck

# Check the website text against the Simplified Technical English rules (website/STYLE.md)
website-lint:
    node tasks/website/ste-check.mjs

# Start the website dev server
website-dev:
    pnpm -C website run dev

# Build the website into website/dist
website-build:
    pnpm -C website run build

# Start a new built-in rule: prints where to put it
new-rule name:
    @echo "1. add crates/oxcruise_rules/src/rules/{{name}}.rs with declare_rule! + impl Rule"
    @echo "2. export it from crates/oxcruise_rules/src/rules/mod.rs"
    @echo "3. add it to register_rules! in crates/oxcruise_rules/src/registry.rs"
    @echo "4. add pass/fail cases to crates/oxcruise_rules/tests/rules.rs"
