# Contributing to oxcruise

Thanks for helping improve oxcruise! This guide walks through setting up your environment, running checks, navigating the codebase, and opening a pull request.

For performance and API-consistency guidelines, see [AGENTS.md](AGENTS.md) — they apply to human contributors as much as to coding agents.

## Getting started

### Prerequisites

- **Rust** (stable toolchain — `rust-toolchain.toml` installs `clippy` and `rustfmt`)
- **Node.js** 22.22.2+ (CI uses 24) and **[pnpm](https://pnpm.io)**
- **[just](https://github.com/casey/just)** for running workspace recipes

### Setup and first run

```sh
git clone https://github.com/greeeg/oxcruise
cd oxcruise
just install        # installs JS dependencies and git hooks (lefthook)
just --list         # see all available recipes
```

Build and run locally:

```sh
cargo run -p oxcruise -- src   # standalone binary (fast, no JS plugin runtime)
just oxcruise-node-debug       # native napi addon + JS bundle into npm/oxcruise/dist
just oxcruise-node             # release build of the addon + JS bundle
```

> **Note:** The standalone binary has no JS runtime — it evaluates TS/JS configs via a `node` subprocess and cannot run JS plugins. Build the Node package (`just oxcruise-node-debug`) when working on plugins or running Node tests.

## Checking your change

Run everything CI checks before opening a PR:

```sh
just ready
```

Or run individual checks as you iterate:

| Recipe | What it runs |
|---|---|
| `just fmt` | `cargo fmt` and `oxfmt` on JS/TS files |
| `just lint` | `cargo clippy` (`-D warnings`), with and without the `napi` feature |
| `just js-lint` | `oxlint` (`--deny-warnings`) and typecheck for `tasks/conformance` |
| `just test` | `cargo test --workspace` |
| `just node-test` | `tsc` and vitest for `apps/oxcruise` (run `just oxcruise-node-debug` first) |
| `just visualizer-check` | Typecheck, test, rebuild the viewer, and verify committed assets are fresh |
| `just website-typecheck` | Typecheck `website/` TypeScript files |
| `just website-lint` | Check website prose and generated reference tables against [website/STYLE.md](website/STYLE.md) |
| `just dogfood` | Run `oxcruise` on `apps/oxcruise` and `apps/visualizer` |
| `just smoke` | Pack npm packages, install in a fresh project, and run `npx oxcruise` |
| `just conformance` | Diff output against dependency-cruiser ([tasks/conformance](tasks/conformance/README.md)) |
| `just bench` | Criterion benchmarks ([tasks/benchmark](tasks/benchmark/README.md)) |

Git hooks ([lefthook](lefthook.yml)) automatically run `cargo fmt`, `oxfmt`, and the README sync on commit. If you format JS/TS manually, always pass explicit file paths (`pnpm exec oxfmt <files>`) — running `oxfmt` with no arguments reformats JSON, TOML, and Markdown across the repo.

## Architecture

oxcruise validates and visualises JS/TS module graphs on the oxc toolchain.

### Repository layout

| Path | Responsibility |
|---|---|
| `crates/oxcruise_core` | Pure data model (`Graph`, `Module`, `Edge`, `DepKinds`, `Violation`, `LineIndex`). No I/O. |
| `crates/oxcruise_extract` | Parses one file into `FileFacts` (imports, exports, suppressions, SFC/MDX blocks, static tool configs). Drops the oxc arena immediately after extraction. |
| `crates/oxcruise_resolve` | Shared ESM/CJS `oxc_resolver` instances, dependency classification (`core`, `local`, `npm-*`, `aliased-*`), `package.json` & script lookup, workspace discovery. |
| `crates/oxcruise_graph` | Parallel file walker and graph builder, glob path matcher, and opt-in analyses (Tarjan SCC, shortest cycles, reachability, export liveness, metrics). |
| `crates/oxcruise_config` | `OxcruiseConfig` schema (`serde` + `schemars`), JSONC, `extends` layering, and JS/TS config loading. |
| `crates/oxcruise_macros` | `declare_rule!` macro for rule metadata, options, and doc-comment extraction. |
| `crates/oxcruise_rules` | `Rule` trait, built-in rules, registry, declarative `forbid` compiler, and rule engine (overrides, suppressions, ordering). |
| `crates/oxcruise_report` | `CruiseResult` JSON model and built-in reporters (streaming JSON, human, GitHub, GitLab, Markdown, SARIF, text). |
| `crates/oxcruise_visualize` | Compact graph data and prebuilt static assets (`apps/visualizer`) for `--visualize`. |
| `apps/oxcruise` | Binary + `cdylib` crate: CLI (`CliRunner`), `--baseline`, `--fix`, napi bindings (`napi` feature), and Node JS host (`src-js/`). |
| `apps/visualizer` | Web app powering `--visualize`. |
| `npm/oxcruise` | Published npm package; `npm/<triple>` holds the `@oxcruise/binding-*` platform packages. |
| `tasks/` | Conformance suite, benchmarks, npm smoke tests, and website reference generators. |
| `website/` | Documentation site ([oxcruise.dev](https://oxcruise.dev)) and [writing style guide](website/STYLE.md). |

### Data flow

```text
CLI / napi run()
  │
  ▼
ConfigLoader ──▶ OxcruiseConfig ──▶ Engine::new (compiles & validates all rules at once)
  │
  ▼
Parallel walk & extract
  • One graph thread owns the visited set
  • Rayon workers: read → parse (per-thread arena) → extract → resolve → send facts back
  │
  ▼
Freeze graph (deterministic sorted ModuleIds, forward/reverse CSR)
  │
  ▼
Opt-in analyses (only what enabled rules/plugins request: SCC, reachability, symbols, file tree)
  │
  ▼
Rules (par_iter with per-task buffers, no locks) + JS plugins (one batched call over flat u32 buffer)
  │
  ▼
Suppressions → cycle deduplication → deterministic sort → optional --baseline / --fix
  │
  ▼
Reporter (JSON, human, GitHub, text, or plugin reporter) ──▶ exit code (0 ok, 1 errors, 2 bad input)
```

### Key design principles

- **Deterministic at any thread count.** The frozen CSR graph and output are identical across 1, 2, and 8 threads (covered by tests).
- **Opt-in work.** Analyses—including symbol/export extraction—only run when a rule, plugin, or flag requests them (`Rule::requirements()`).
- **Batched JS plugins.** The napi host serializes the finished graph once into a flat little-endian `u32` buffer (`apps/oxcruise/src/js_plugins/graph_buffer.rs`), and JS wraps it in `Uint32Array` views with lazy string decoding.
- **Single source of truth.** `OxcruiseConfig` generates the JSON schema, TypeScript types, and config docs; `declare_rule!` doc comments generate the rule reference pages.

For user-facing details on [languages](website/src/pages/features/languages.mdx), [configuration](website/src/pages/guide/configuration.mdx), [rules](website/src/pages/reference/rules/index.mdx), [JS plugins](website/src/pages/features/js-plugins.mdx), and [output formats](website/src/pages/features/output-formats.mdx), see `website/src/pages/`.

## Common tasks

### Add a built-in rule

Run `just new-rule my_rule` for a quick checklist:

1. Create `crates/oxcruise_rules/src/rules/my_rule.rs` with `declare_rule!` and `impl Rule` (struct `MyRule` becomes rule `my-rule`).
2. Pick a category (`correctness`, `suspicious`, `style`, or `restriction`), declare `requirements()`, and implement `check_module`, `check_edge`, and/or `check_graph`.
3. Export the module from `crates/oxcruise_rules/src/rules/mod.rs` and register it in `crates/oxcruise_rules/src/registry.rs`.
4. Add pass and fail cases in `crates/oxcruise_rules/tests/rules.rs`.
5. Run `just website-gen` to generate its reference page (doc comments follow [website/STYLE.md](website/STYLE.md)).

### Add or change a config option

Edit `crates/oxcruise_config/src/config.rs`, run `just config-ts` and `just website-gen`, and update any prose guides if needed. Prefer reusing an existing option before adding a new one.

### Change the plugin API

Update the Rust types, the graph buffer (bump `VERSION` in both `apps/oxcruise/src/js_plugins/graph_buffer.rs` and `apps/oxcruise/src-js/plugins/graph.ts`, then run `just js-fixtures`), `apps/oxcruise/src-js/plugins/types.ts`, tests, and the plugin docs in `website/src/`.

### Work on the visualizer

Run `just visualizer-dev` to rebuild the viewer on save into `apps/visualizer/dev-site`. Before committing, run `just visualizer-build` and commit the updated `crates/oxcruise_visualize/assets`.

### Work on the documentation

Run `just website-dev` to preview the site locally. Follow [website/STYLE.md](website/STYLE.md) and run `just website-lint` to check prose rules.

## Generated files

Never hand-edit generated files — edit the source, regenerate, and commit both. CI fails if they are out of sync.

| Generated files | Source | Command |
|---|---|---|
| `npm/oxcruise/configuration_schema.json`, `apps/oxcruise/src-js/config.generated.ts`, `apps/oxcruise/src-js/plugins/kinds.generated.ts` | `crates/oxcruise_config/src/config.rs`, `crates/oxcruise_core/src/kinds.rs` | `just config-ts` |
| `website/src` reference pages (rules, config, CLI) | Doc comments in `declare_rule!`, `config.rs`, `args.rs` | `just website-gen` |
| `npm/oxcruise/README.md`, `npm/oxcruise/LICENSE`, `npm/oxcruise/skills/oxcruise/SKILL.md` | `README.md`, `LICENSE`, `skills/oxcruise/SKILL.md` | `just sync-readme` |
| `crates/oxcruise_visualize/assets` | `apps/visualizer` | `just visualizer-build` |
| Graph-buffer test fixtures | `apps/oxcruise/src/js_plugins/graph_buffer.rs` | `just js-fixtures` |
| `insta` snapshots | Code under test | `INSTA_UPDATE=always cargo test` (review the diff or use `cargo insta review`) |

## Submitting a pull request

1. Branch from `master`. Keep changes focused and split unrelated ideas into separate PRs.
2. Add or update tests and docs when behaviour changes.
3. Regenerate any affected [generated files](#generated-files) and run `just ready`.
4. **Performance changes:** run `cargo bench` or `node tasks/benchmark/dependency-cruiser.mjs` / `node tasks/benchmark/knip.mjs` before and after, include the numbers in the PR, and verify output is unchanged.
5. Fill in the PR template with what changed, why, and how to test it.

CI (`.github/workflows/ci.yml`) runs on Linux by default. Prefix a commit message with `[full-ci]` to also run Rust checks on macOS and Windows.

## Reporting bugs & requesting features

- **Bugs:** open an issue with the bug report template — include the command, config, output, `oxcruise --version`, and ideally a minimal reproduction repo.
- **New rules or options:** use the feature request template.

## Releases

Publishing a GitHub release triggers `.github/workflows/publish.yml`, which builds platform bindings and publishes to npm. The tag is the bare version (`0.3.0`), and every `npm/*/package.json` must match.

1. Bump the version in the root `Cargo.toml` and every `npm/*/package.json`, then run `cargo check` to update `Cargo.lock`.
2. Run `just ready`, commit with the version as the message (`0.3.0`), and merge to `master`.
3. Copy [.github/RELEASE_TEMPLATE.md](.github/RELEASE_TEMPLATE.md) to `release-notes.md` and fill it in using `git log PREVIOUS..HEAD`.
4. Create the release (this creates the tag and starts publishing):

   ```sh
   gh release create 0.3.0 --target master --title 0.3.0 --notes-file release-notes.md
   ```

5. Approve the `publish` environment in GitHub Actions once the build jobs finish.

## License

By contributing, you agree that your contribution is licensed under the [MIT license](LICENSE).
