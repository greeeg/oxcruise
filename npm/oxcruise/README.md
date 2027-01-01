<p align="left">
  <img src="https://github.com/greeeg/oxcruise/blob/master/.github/assets/logo.png?raw=true" alt="oxcruise" width="240" />
</p>

[![npm version](https://img.shields.io/npm/v/oxcruise)](https://www.npmjs.com/package/oxcruise)
[![npm downloads](https://img.shields.io/npm/dw/oxcruise)](https://www.npmjs.com/package/oxcruise)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/greeeg/oxcruise/blob/master/LICENSE)

Zero-config architecture rules, unused code detection, and interactive graph visualization for JS/TS. Built on [oxc](https://oxc.rs).

[Documentation](https://oxcruise.dev) · [Live demo (Cal.com)](https://cal-diy-visualizer.oxcruise.dev/) · [Quick start](#quick-start) · [Benchmarks](#benchmarks) · [Built-in rules](#built-in-rules)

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

## Highlights

- **Fast.** Parallel read, parse, extract, and resolve across every core with linear-time graph analysis ([benchmarks](https://github.com/greeeg/oxcruise/blob/master/tasks/benchmark/README.md)).
- **One parser, zero peer dependencies.** JS, TS, JSX, TSX, Vue, Svelte, Astro, and MDX with exact `type-only` tracking — no `typescript` required.
- **Monorepo-aware.** Resolves workspace packages, `#imports`, and the nearest `tsconfig.json` per file.
- **Sensible defaults.** Rules are grouped into categories (`correctness` as `error`, `suspicious` as `warn`), globs are the only pattern language, and type-only cycles are ignored.
- **Expressive architecture rules.** Built-in layers, visibility, folder structure, and `forbid` rules with `{name}` captures and `!` negation.
- **Unused code detection.** Finds unused exports, packages, and files with `package.json` `scripts` and tool-config awareness ([vs. Knip](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/compare/knip.mdx)).
- **Incremental adoption.** Git-diff PR gating (`--diff=origin/main`), ratcheting baselines (`--baseline`, `--prune-baseline`), workspace scoping (`--workspace`), multi-pass automatic fixes (`--fix`, `--fix-dry-run`, `--fix-dangerously`), interactive graph visualization (`--visualize`), and TypeScript plugins.

## Benchmarks

Real-world monorepo benchmark on [`twentyhq/twenty`](https://github.com/twentyhq/twenty) `v2.9.0` (20,437 modules across 19 TypeScript workspaces, best of 3 runs on an 11-core Apple M3 Pro):

| Workload (`twentyhq/twenty`, 20,437 modules)                      | oxcruise (cold)     | Fallow 4.2 (cold)      | Knip 6.59               | dependency-cruiser 18.9        |
| ----------------------------------------------------------------- | ------------------- | ---------------------- | ----------------------- | ------------------------------ |
| Dead code (`unused-modules`, `unused-exports`, `unused-packages`) | **0.27 s** / 253 MB | 1.33 s / 540 MB (5.0×) | 2.73 s / 849 MB (10.2×) | —                              |
| Circular dependencies                                             | **0.25 s** / 211 MB | 1.23 s / 532 MB (4.8×) | —                       | 35.22 s / 1671 MB (**138.8×**) |

See [full benchmark results](https://github.com/greeeg/oxcruise/blob/master/tasks/benchmark/results.md) (including warm-cache Fallow numbers, `--production`, synthetic 1k–100k module scaling, and Criterion micro-benchmarks) and [reproduction instructions](https://github.com/greeeg/oxcruise/blob/master/tasks/benchmark/README.md).

## Quick start

Requires Node.js 22.18+.

```sh
npm install --save-dev oxcruise
npx oxcruise           # check the current directory
npx oxcruise src       # check a specific entry
npx oxcruise --init    # scaffold oxcruise.config.ts
```

Common workflows:

```sh
npx oxcruise --diff=origin/main                           # fail only on newly introduced violations
npx oxcruise --diff=origin/main -f markdown               # concise Markdown summary for PR comments
npx oxcruise --workspace "@acme/web"                      # scope checks and fixes to matching workspaces
npx oxcruise --visualize                                  # self-contained HTML report in ./oxcruise-report.html
npx oxcruise --visualize --diff=origin/main               # git diff and blast-radius HTML report
npx oxcruise --write-baseline .oxcruise-baseline.json     # snapshot existing violations
npx oxcruise --baseline .oxcruise-baseline.json           # fail only on new violations
npx oxcruise --fix-dry-run                                # preview automatic fixes without modifying disk
npx oxcruise --fix                                        # apply automatic fixes (multi-pass)
npx oxcruise -f github                                    # GitHub Actions annotations (also gitlab, sarif, markdown)
npx oxcruise --rules                                      # list built-in rules
```

Exits `0` when clean, `1` on errors (add `--deny-warnings` or `--max-warnings <N>` for warnings), and `2` on invalid input. See the [CLI reference](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/reference/cli.mdx) for all flags.

## Interactive architecture maps

Run `npx oxcruise --visualize` to generate a single self-contained HTML report (no server required, works in GitHub PR Artifacts). [**Explore the live interactive Cal.com demo →**](https://cal-diy-visualizer.oxcruise.dev/)

<a href="https://cal-diy-visualizer.oxcruise.dev/">
  <img src="https://github.com/greeeg/oxcruise/blob/master/.github/assets/visualizer-map.png?raw=true" alt="Interactive architecture map of Cal.com packages generated by oxcruise" width="100%" />
</a>

<details>
<summary>Preview Git diff &amp; blast-radius mode (<code>npx oxcruise --visualize --diff=origin/main</code>)</summary>

<p></p>

<img src="https://github.com/greeeg/oxcruise/blob/master/.github/assets/visualizer-diff.png?raw=true" alt="Git diff and blast-radius HTML architecture report generated by oxcruise" width="100%" />

</details>

### GitHub Actions PR gate

Gate pull requests on newly introduced violations only (no baseline file needed) and attach a blast-radius HTML map as a PR artifact:

```yaml
- run: npx oxcruise --diff=origin/main -f github
- if: always()
  run: npx oxcruise --visualize=oxcruise-diff.html --diff=origin/main
- uses: actions/upload-artifact@v4
  if: always()
  with:
    name: oxcruise-diff-report
    path: oxcruise-diff.html
```

## Configure

Create `oxcruise.config.ts` or `.oxcruiserc.json` (JSONC with `$schema` support):

```ts
// oxcruise.config.ts
import { defineConfig } from "oxcruise";

export default defineConfig({
  entries: ["src"],
  ignorePatterns: ["src/generated/**"], // .gitignore is honoured automatically
  rules: {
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

Silence a single violation inline:

```ts
// oxcruise-ignore-next-line circular-dependencies -- registry needs the plugin list
import { plugins } from "./plugins";
```

See [Configuration](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/guide/configuration.mdx) (including composable `oxcruise/presets` helpers like `hexagonalPreset`, `featureSlicedPreset`, `bulletproofPreset`, and `deepModulesPreset`), the [config reference](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/reference/config.mdx), and the bundled AI Agent Skill ([`skills/oxcruise/SKILL.md`](https://github.com/greeeg/oxcruise/blob/master/skills/oxcruise/SKILL.md)).

## Built-in rules

| Category      | Default | Rules                                                                                                                                                                       |
| ------------- | ------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `correctness` | error   | `circular-dependencies`, `unresolved-dependencies`, `undeclared-packages`, `dev-dependencies-in-production`, `dependencies-on-tests`, `cross-package-relative-dependencies` |
| `suspicious`  | warn    | `orphan-modules`, `duplicate-packages`, `deprecated-dependencies`, `unused-exports`, `unused-packages`, `unused-modules`                                                    |
| `style`       | off     | `folder-structure`                                                                                                                                                          |
| `restriction` | off     | `layers`, `visibility`, `coupling`, `package-exports`, `barrel-files`, `type-only-dependencies`, `optional-dependencies`, `peer-dependencies`                               |

Disable `unused-exports` to skip symbol extraction, or pass `--production` to exclude tests and dev entries. See the [rules reference](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/reference/rules/index.mdx).

## Plugins & programmatic API

Write TypeScript plugins that inspect the finished graph:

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

Or query the graph directly in architecture tests:

```ts
import { cruise } from "oxcruise";

const g = await cruise({ paths: ["src"] });
expect(g.module("src/ui/page.ts")?.dependsOn("src/db/**")).toBe(false);
```

See [JS plugins](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/features/js-plugins.mdx) and the [programmatic API](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/features/programmatic-api.mdx).

## Coming from dependency-cruiser, Knip, or Fallow?

Oxcruise does not ship an automatic config migrator. Start with `npx oxcruise --init`, or ask a coding agent to convert your existing config file using the mapping guides: [dependency-cruiser](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/compare/dependency-cruiser.mdx#migration) · [Knip](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/compare/knip.mdx#migration) · [Fallow](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/compare/fallow.mdx#migration).

## Documentation

Full docs live at [oxcruise.dev](https://oxcruise.dev) (source in [`website/`](https://github.com/greeeg/oxcruise/tree/master/website)):

- **Guides:** [Quickstart](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/guide/quickstart.mdx) · [Configuration](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/guide/configuration.mdx) · [Monorepos](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/guide/monorepos.mdx)
- **Features:** [Performance](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/features/performance.mdx) · [Languages](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/features/languages.mdx) · [Output formats](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/features/output-formats.mdx) · [Ignore code](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/features/ignore.mdx) · [Automatic fixes](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/features/automatic-fixes.mdx) · [Visualize](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/features/visualize.mdx)
- **Comparisons:** [dependency-cruiser](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/compare/dependency-cruiser.mdx) · [Knip](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/compare/knip.mdx) · [Fallow](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/compare/fallow.mdx)
- **Reference:** [CLI](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/reference/cli.mdx) · [Config](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/reference/config.mdx) · [Rules](https://github.com/greeeg/oxcruise/blob/master/website/src/pages/reference/rules/index.mdx)

