# feat: support `.mdx` file parsing (ESM `import` / `export` extraction)

## What and why

Adds first-class `.mdx` support to Oxcruise so MDX documentation pages, design-system articles, and Storybook MDX stories are discovered, parsed, resolved, and analyzed alongside `.js`/`.ts`/`.jsx`/`.tsx`/`.vue`/`.svelte`/`.astro` modules — with zero new peer dependencies and zero new config keys or CLI flags.

Previously, `.mdx` files were skipped during directory/glob walks, and importing an `.mdx` file or naming one as an explicit entry produced `Unknown file extension` warnings. Components, hooks, and helpers imported only by `.mdx` files were falsely reported by `unused-modules` and `unused-exports`.

Changes:

- **MDX extraction (`crates/oxcruise_extract`)**:
  - Added `"mdx"` to `SOURCE_EXTENSIONS` and implemented a zero-copy scanner (`mdx.rs`) that skips UTF-8 BOM, YAML (`---`) and TOML (`+++`) frontmatter, and CommonMark fenced code blocks.
  - Extracts top-level column-0 ESM `import` and `export` statements using `oxc_parser` (`SourceType::tsx()`), handling blank-line spanning, no-blank-line Markdown/JSX/ASI boundaries, and `parse_error` recovery while mapping all byte spans and line/column locations back to the original `.mdx` file.
  - Parses top-level `{/* oxcruise-ignore-* */}` suppression comments alongside JS comments inside/trailing on ESM blocks.
  - Keeps `.mdx` symbol tracking consistent with Vue/Svelte/Astro SFCs: imports stay `UsedRefs::Opaque` (named imports still record exact imported names), local exports are marked `used_in_file = true`, and `ExportKind::Local` exports clear `fix` so `--fix` never turns `export const x = 1` into Markdown prose (re-export fixes remain enabled).
- **Resolution & conventions (`crates/oxcruise_resolve`, `crates/oxcruise_rules`)**:
  - Added `".mdx"` to `DEFAULT_EXTENSIONS` for extensionless imports targeting `.mdx`.
  - Updated `docusaurus` (`docs/**`, `blog/**`) and added `nextra`, `fumadocs`, and `vocs` conventions in `conventions.json`.
  - Updated `Tester::graph` in `oxcruise_rules/src/testing.rs` to recognize `svelte`, `astro`, and `mdx`.
- **Tests & docs**:
  - Added unit, snapshot (`doc.mdx`), symbol, convention, rule, multi-thread determinism (1/2/8 threads), and CLI integration tests.
  - Updated website docs, `README.md`, `CONTRIBUTING.md`, and regenerated `website/src/pages/reference/rules/index.mdx` and `npm/oxcruise/README.md`.

No JSON output schema changes (`RESULT_VERSION` unchanged) and no plugin graph buffer changes (`VERSION` unchanged).

## How to try it

Run Oxcruise against a project with `.mdx` files (for example this repository's own Vocs docs):

```sh
cargo run -p oxcruise -- website/src/pages -f json
```

Or configure `.mdx` entries and overrides in `oxcruise.config.ts`:

```ts
import { defineConfig } from "oxcruise";

export default defineConfig({
  entries: ["src", "docs/articles/**/article.mdx"],
  rules: {
    "unused-modules": { level: "error", entries: ["docs/articles/**/article.mdx"] },
    "unused-exports": "error",
  },
  overrides: [{ files: "**/*.mdx", rules: { "unused-exports": "off" } }],
});
```

## Checklist

- [x] `just ready` passes (fmt-check, clippy with and without `napi`, `cargo test --workspace`, JS `typecheck` + `vitest`, `visualizer-check`)
- [x] Tests added or updated
- [x] Docs updated if behaviour changed (`website/src`, `README.md`, `CONTRIBUTING.md`, `just website-lint` passes with 0 errors/warnings)
- [x] Generated files regenerated if their sources changed (`just rule-docs`, `just sync-readme`)
- [x] Output shape or plugin API changed? N/A (`RESULT_VERSION` and graph buffer `VERSION` unchanged)

## Performance

- Pure Markdown `.mdx` files with no top-level `import`/`export` perform a single linear byte scan with **0** `oxc_parser` calls and **0** heap allocations.
- Standard `.mdx` files perform **1** `oxc_parser` call per ESM block, reusing the thread-local `Allocator` with zero string copies.
- `cargo bench -p oxcruise_extract --bench extract -- --quick`: `extract/mdx-20-imports` runs in ~7.61 µs (~349 MiB/s).
- Output is verified deterministic across 1, 2, and 8 threads in `crates/oxcruise_graph/tests/cruise.rs`.
