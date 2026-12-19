---
name: oxcruise
description: Validate JS/TS module graphs, enforce architecture boundaries, detect unused code/exports/dependencies, and visualize architecture with oxcruise.
---

# Oxcruise Agent Skill

Use `oxcruise` to inspect JS/TS module graphs, enforce architectural boundaries, find dead code (unused files, exports, packages, type-only dependencies), and gate PRs on newly introduced violations.

## Quick Commands

### 1. Check the whole project (fast JSON for parsing)
```sh
npx oxcruise -f json
```

### 2. Gate a PR on newly introduced violations only
Compares the working tree (or `HEAD`) against a git ref in memory without needing a baseline file:
```sh
npx oxcruise --diff=origin/main -f json
# Or against HEAD for local uncommitted changes:
npx oxcruise --diff
# Or Markdown summary for PR comments:
npx oxcruise --diff=origin/main -f markdown
```

### 3. Fast blast-radius check on changed files and their dependents
```sh
npx oxcruise --affected=origin/main -f json
```

### 4. Scope checks and fixes to specific monorepo workspaces
Resolves the full cross-package graph accurately while reporting (and fixing) only matching packages:
```sh
npx oxcruise --workspace "@acme/web" --workspace "packages/ui*" -f json
```

### 5. Preview and apply automatic fixes
Always preview with `--fix-dry-run` before applying destructive fixes:
```sh
# Preview safe fixes (unused exports, unused dependencies) without touching disk:
npx oxcruise --fix-dry-run

# Apply safe fixes (repeats automatically until convergence):
npx oxcruise --fix

# Preview or apply destructive fixes (deleting files reported by unused-modules):
npx oxcruise --fix-dry-run --fix-dangerously
npx oxcruise --fix-dangerously
```

### 6. Production dead-code check
Ignores tests, dev entries, and `devDependencies`:
```sh
npx oxcruise --production -f json
```

### 7. Discover available rules and active configuration
```sh
npx oxcruise --rules -f json
npx oxcruise --print-config
```

### 8. Override a single rule from the CLI
```sh
npx oxcruise --rule unused-exports=error --rule type-only-dependencies=warn
```

### 9. Interactive HTML architecture report & blast-radius diff
```sh
npx oxcruise --visualize=report.html
npx oxcruise --visualize=diff.html --diff=origin/main
```

## Programmatic API

For custom scripts or tooling, import `cruise` from `oxcruise`:
```ts
import { cruise } from "oxcruise";

const result = await cruise({ entries: ["src"], production: true });
```

## Working Guidelines

- Prefer `-f json` when parsing violations programmatically.
- Exit codes: `0` = no errors (warning-level violations may still exist; inspect `-f json` violations to detect warnings), `1` = error-level violations, `--max-warnings` exceeded, or `--fail-on-stale-baseline` triggered, `2` = invalid config/CLI input.
- Never silence a legitimate architecture violation with `// oxcruise-ignore-next-line` unless the user explicitly asks; fix the import or boundary instead.
- Use `--diff=origin/main` in CI or during PR review to avoid being blocked by pre-existing issues.
