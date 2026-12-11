<p align="left">
  <img src="https://github.com/greeeg/oxcruise/blob/master/.github/assets/logo.png?raw=true" alt="oxcruise" width="240" />
</p>

Zero-config architecture rules, unused code detection, and graph visualization. Built on [oxc](https://oxc.rs).

```sh
npx oxcruise src
```

```text
error[circular-dependencies]: circular dependency: src/a.ts → src/b.ts → src/a.ts
  --> src/a.ts:1:19
   |
 1 | import { b } from "./b";
   |                   ^^^^^
   = cycle:
     ╭─▶ src/a.ts
     ╰── src/b.ts

✖ 1 problem (1 error, 0 warnings) in 24 modules, 31 dependencies
```

It needs no config to start. The default rules catch circular imports, unresolvable imports, undeclared and dev-only
dependencies, and orphan modules. When you need more, you add layers, `forbid` rules and plugins.

## Why

- **Fast.** Reading, parsing, extracting and resolving run in parallel on every core, and cycles are found with one pass
  over the whole graph. See [Performance](website/src/pages/features/performance.mdx) and the [benchmarks](tasks/benchmark/README.md).
- **One parser, no peer dependencies.** TS, TSX, MTS, CTS, JSX, Vue, Svelte, Astro and MDX, with exact `type-only` information.
  You do not install `typescript`.
- **Monorepo-aware.** The nearest `tsconfig.json` per file, workspace packages and `#imports`.
- **Good defaults, few knobs.** Like oxlint, rules come in categories (`correctness` is on as `error`, `suspicious` as
  `warn`), globs are the only pattern language, and cycles that exist only through `import type` are not reported.
- **Rules that say what you mean.** Layers, folder visibility, folder structure, `{name}` captures and `!` negation in globs.
- **Plugins in TypeScript** that see the finished graph, plugin reporters, and a programmatic API for architecture tests.
- **Unused code.** Unused exports, dependencies and files, modeled on [Knip](https://knip.dev), with `devEntries`, `package.json` `scripts`, and static tool-config awareness. See [Compare with Knip](website/src/pages/compare/knip.mdx).
- **Ratcheting baselines.** `--write-baseline`, `--baseline`, and `--fail-on-stale-baseline` let you adopt rules incrementally without blocking on existing violations.
- **A migration path.** `oxcruise --migrate` converts your `.dependency-cruiser.*` file and says what it could not carry over. See [Compare with dependency-cruiser](website/src/pages/compare/dependency-cruiser.mdx).

## Quick start

Oxcruise needs Node.js 22.18 or later.

```sh
npm install --save-dev oxcruise
npx oxcruise                       # check the current folder with the default rules
npx oxcruise src                   # start at src instead
npx oxcruise --init                # write a starter oxcruise.config.ts
```

The command exits with `0` when there are no errors, `1` when there are errors, and `2` for a bad flag or config file.

Other things to try:

```sh
npx oxcruise --visualize                          # an interactive architecture site in ./oxcruise-report
npx oxcruise --write-baseline .oxcruise-baseline.json  # snapshot current violations
npx oxcruise --baseline .oxcruise-baseline.json --fail-on-stale-baseline
npx oxcruise --rule unused-exports:types=false    # override a rule level or option from the CLI
npx oxcruise -f github                            # annotations in GitHub Actions
npx oxcruise --rules                              # the built-in rules by category
npx oxcruise --print-config                       # the config after defaults and `extends`
```

Add `--deny-warnings` or `--max-warnings <N>` to fail a CI run on warnings.

## Configure

Write the config in `oxcruise.config.ts`, or in `.oxcruiserc.json` (comments allowed, and a `$schema` for editors):

```ts
// oxcruise.config.ts
import { defineConfig } from "oxcruise";

export default defineConfig({
  entries: ["src"],
  ignorePatterns: ["src/generated/**"], // .gitignore is always honoured
  categories: { correctness: "error", suspicious: "warn" }, // this is the default
  rules: {
    "circular-dependencies": "error",
    layers: {
      level: "error",
      layers: { ui: "src/ui/**", domain: "src/domain/**" },
      allow: { ui: ["domain"], domain: [] },
    },
  },
  forbid: [
    {
      name: "feature-isolation",
      message: "features must not import each other",
      from: "src/features/{feature}/**",
      to: ["src/features/**", "!src/features/{feature}/**"],
    },
    { name: "no-node-in-browser", from: "src/web/**", to: { kind: "builtin" } },
  ],
  overrides: [{ files: ["scripts/**"], rules: { "dev-dependencies-in-production": "off" } }],
});
```

To silence one violation, say why in a comment:

```ts
// oxcruise-ignore-next-line circular-dependencies -- the registry needs the plugin list
import { plugins } from "./plugins";
```

See [Configuration](website/src/pages/guide/configuration.mdx) and the [config reference](website/src/pages/reference/config.mdx)
for every key.

## Built-in rules

Run `npx oxcruise --rules` for the list on your version.

| Category      | Default | Rules                                                                                                                                                                       |
| ------------- | ------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `correctness` | error   | `circular-dependencies`, `unresolved-dependencies`, `undeclared-packages`, `dev-dependencies-in-production`, `dependencies-on-tests`, `cross-package-relative-dependencies` |
| `suspicious`  | warn    | `orphan-modules`, `duplicate-packages`, `deprecated-dependencies`, `unused-exports`, `unused-packages`, `unused-modules`                                                    |
| `style`       | off     | `folder-structure`                                                                                                                                                          |
| `restriction` | off     | `layers`, `visibility`, `optional-dependencies`, `peer-dependencies`                                                                                                        |

Only `unused-exports` triggers the extra symbol walk (the other default rules skip it). Set `unused-exports` to `off` in `rules` to skip the symbol walk, add `--production` to leave
tests and dev entries out, `--rule <spec>` to override rule levels or options from the CLI, and `--fix` to apply automatic repairs.
See [Rules and categories](website/src/pages/features/rules-and-categories.mdx) and the [rule reference](website/src/pages/reference/rules/index.mdx).

## Plugins and the API

A plugin rule runs over the finished graph:

```ts
import { definePlugin } from "oxcruise/plugin";

export default definePlugin({
  meta: { name: "acme" },
  rules: {
    "max-fan-out": {
      create: (ctx) => ({
        module(m) {
          /* ctx.report({ module: m, message }) */
        },
      }),
    },
  },
});
```

The same graph is available from code, for architecture tests:

```ts
import { cruise } from "oxcruise";

const g = await cruise({ paths: ["src"] });
expect(g.module("src/ui/page.ts")?.dependsOn("src/db/**")).toBe(false);
```

See [JS plugins](website/src/pages/features/js-plugins.mdx) and the [programmatic API](website/src/pages/features/programmatic-api.mdx).

## Coming from dependency-cruiser

Run `npx oxcruise --migrate`. It reads your `.dependency-cruiser.*` file, writes `oxcruise.config.ts`, and lists what it could
not convert. [Compare with dependency-cruiser](website/src/pages/compare/dependency-cruiser.mdx#migration) explains the mapping and lists
where Oxcruise behaves differently (it is tested against dependency-cruiser 18.7).

## Documentation

The documentation site is at [oxcruise.dev](https://oxcruise.dev) (source in [`website/`](website), built with [Vocs](https://vocs.dev)):

- Guide: [Quickstart](website/src/pages/guide/quickstart.mdx), [Configuration](website/src/pages/guide/configuration.mdx),
  [Monorepos](website/src/pages/guide/monorepos.mdx)
- Features: [Performance](website/src/pages/features/performance.mdx), [Languages](website/src/pages/features/languages.mdx),
  [Output formats](website/src/pages/features/output-formats.mdx), [Ignore code](website/src/pages/features/ignore.mdx),
  [Automatic fixes](website/src/pages/features/automatic-fixes.mdx), [Visualize the graph](website/src/pages/features/visualize.mdx)
- Compare: [dependency-cruiser](website/src/pages/compare/dependency-cruiser.mdx), [Knip](website/src/pages/compare/knip.mdx), [Fallow](website/src/pages/compare/fallow.mdx)
- Reference: [CLI](website/src/pages/reference/cli.mdx), [config](website/src/pages/reference/config.mdx),
  [rules](website/src/pages/reference/rules/index.mdx)

<!-- repo-only:start -->

## Development

```sh
just ready                 # fmt, clippy, cargo test, typecheck, vitest, visualizer-check
just oxcruise-node-debug   # build the napi addon + bundle the JS (needed by the vitest e2e tests)
just smoke                 # npm pack, install the tarballs into a fresh project, run npx oxcruise
just conformance           # diff against dependency-cruiser 18.7
just bench
just website-dev           # the documentation site (website/); `just website-gen` regenerates its reference pages
just sync-readme           # copy this README and LICENSE into npm/oxcruise/ (the pre-commit hook does it too)
```

Requires Rust (stable), Node ≥ 22.18 and pnpm. `pnpm install` also installs the git hooks ([lefthook](https://lefthook.dev)):
`pre-commit` formats staged Rust (rustfmt) and JS/TS ([oxfmt](https://oxc.rs/docs/guide/usage/formatter)) files. CI checks the same formatting, so `git commit --no-verify` only defers the failure.
For the design of the code, read the [Architecture](CONTRIBUTING.md#architecture) section of CONTRIBUTING.md.

The npm package gets a copy of this README with its relative links rewritten to GitHub URLs (`tasks/npm/sync-readme.mjs`, run by the
pre-commit hook and checked in CI). Do not edit `npm/oxcruise/README.md`.
Keep links relative, and put anything meant for contributors between the `repo-only` comments.

<!-- repo-only:end -->
