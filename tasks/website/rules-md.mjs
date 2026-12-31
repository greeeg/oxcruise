// Writes the rules reference of the website from `oxcruise --rules -f json` and conventions.json.
// Usage: oxcruise --rules -f json | node tasks/website/rules-md.mjs website/src
// Output: <out>/pages/reference/rules/index.mdx, one <rule>.mdx per rule, and
// <out>/rules-sidebar.generated.ts (the sidebar entries of the rule pages).
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { GENERATED, capitalize, cell, escapeMdx, write, yaml } from "./lib.mjs";

const out = process.argv[2];
if (!out) throw new Error("usage: rules-md.mjs <website/src>");
const rules = JSON.parse(readFileSync(0, "utf8"));
const byCategory = Map.groupBy(rules, (r) => r.category);
const order = ["correctness", "suspicious", "style", "restriction"];
const categories = order.filter((c) => byCategory.has(c));
// what a category does when the config does not mention it
const defaults = { correctness: "error", suspicious: "warn" };
const level = (category) => defaults[category] ?? "off";
const source = "the declare_rule! doc comments";
const rulesDir = join(out, "pages/reference/rules");

// Demote the `###` headings of the doc comments to `##`: the page title is the `#` heading.
const body = (docs) => escapeMdx(docs.replace(/^### /gm, "## "));
// The first sentence of the "What it does" paragraph: the same text as `oxcruise --rules`.
const firstSentence = (docs) => {
  const paragraph = docs
    .split(/^### /m)
    .find((section) => section.startsWith("What it does"))
    ?.split("\n")
    .slice(1)
    .join("\n")
    .trim()
    .split(/\n\s*\n/)[0]
    .replace(/\s+/g, " ");
  if (!paragraph) throw new Error("a rule has no 'What it does' paragraph");
  let inCode = false;
  for (let i = 0; i < paragraph.length; i++) {
    if (paragraph[i] === "`") {
      inCode = !inCode;
    } else if (!inCode && paragraph[i] === "." && paragraph[i + 1] === " ") {
      return paragraph.slice(0, i + 1);
    }
  }
  return paragraph;
};

// The example of the rule page. The first `json` block of the "Example" section of the docs is the
// options object of the rule. A rule that has no such block is shown with its level only.
const optionsExample = (docs) => {
  const section = docs.split(/^### /m).find((s) => s.startsWith("Example"));
  const block = section?.match(/```json\n([\s\S]*?)```/)?.[1];
  return block ? JSON.parse(block) : undefined;
};
// A rule that is `error` by default needs another level to show a change.
const exampleLevel = (category) => (level(category) === "error" ? "warn" : "error");
const configExample = (r) => {
  const options = optionsExample(r.docs);
  const levelText = exampleLevel(r.category);
  const setting = options
    ? JSON.stringify({ level: levelText, ...options }, null, 2).replace(/\n/g, "\n    ")
    : `"${levelText}"`;
  return `{\n  "rules": {\n    "${r.name}": ${setting}\n  }\n}`;
};
const optionsText = (docs) =>
  optionsExample(docs)
    ? "The object has the `level` first, then the options of the rule."
    : /^### Options$/m.test(docs)
      ? "To set options, use an object: the `level`, then the options of the rule."
      : "";
const fixableLabel = (r) => {
  if (r.fixKind === "dangerous") return "yes (`--fix-dangerously`)";
  if (r.fixKind === "safe" || r.fixable) return "yes";
  return "no";
};

let index = `---
title: "Rules"
description: "All built-in oxcruise rules, by category."
---

${GENERATED("rule-docs", source)}
# Rules

Oxcruise has ${rules.length} built-in rules. Each rule is in one category.
A category switches all its rules on or off together. See [Rules and categories](/features/rules-and-categories).

| Rule | Category | Default |
|---|---|---|
${rules.map((r) => `| [\`${r.name}\`](/reference/rules/${r.name}) | ${r.category} | ${level(r.category)} |`).join("\n")}

`;
for (const cat of categories) {
  index += `## ${capitalize(cat)}\n\nDefault level: \`${level(cat)}\`.\n\n`;
  for (const r of byCategory.get(cat))
    index += `* [\`${r.name}\`](/reference/rules/${r.name}): ${escapeMdx(firstSentence(r.docs))}\n`;
  index += "\n";
}

// The tool conventions behind `unused-exports`, `unused-modules` and `unused-packages`, from the
// same JSON the rules embed, so the table and the code cannot drift apart.
const conventions = JSON.parse(
  readFileSync(
    join(
      dirname(fileURLToPath(import.meta.url)),
      "../../crates/oxcruise_rules/src/conventions.json",
    ),
    "utf8",
  ),
);
const code = (list) => list.map((g) => `\`${g}\``).join("<br />") || "–";
index += `## Conventions

A convention tells the \`unused-*\` rules what a tool loads by itself.
A convention is active in a \`package.json\` that declares one of its packages.
When a convention lists no packages, it is always active.

* The entry points are globs relative to that \`package.json\`. They are production files that the tool loads.
* The dev entry points are globs for tests, stories and tool configuration files. They are entry points in a normal run, and \`--production\` skips them.
* The \`unused-packages\` and \`type-only-dependencies\` rules count the packages of a convention as used.
* Framework conventions (such as \`next\`, \`remix\`, \`react-router\`, \`astro\` and \`sveltekit\`) also list framework export names. \`unused-exports\` keeps them alive when \`includeEntryExports\` is \`true\`, and skips duplicate-export reports when both names belong to the framework.
* Use the \`conventions\` option of the rules to switch conventions off or to select some of them.

| Convention | Active when it declares | Entry points | Dev entry points | Packages used |
|---|---|---|---|---|
${conventions.map((c) => `| ${c.name} | ${cell(code(c.when))} | ${cell(code(c.entries ?? []))} | ${cell(code(c.devEntries ?? []))} | ${cell(code(c.uses))} |`).join("\n")}

### Tool configuration files

Oxcruise also reads the configuration files of these tools statically without running JavaScript.
This discovery runs whenever a supported file exists beside a \`package.json\`, even if a workspace root declares the tool.
In JS and TS configuration files, static \`import\`, \`export\` and \`require\` statements also mark packages as used.
The \`conventions\` option controls this discovery together with the table above.
Bundler, Next.js, Drizzle and Wrangler entries are production entry points; test runners, Storybook, Babel and ESLint entries are dev entry points that \`--production\` skips.

| Convention | Files read | Entry points | Packages used |
|---|---|---|---|
| vite | \`vite.config.*\`<br />\`index.html\` and custom HTML inputs | \`build.rollupOptions.input\`, \`build.rolldownOptions.input\`, \`build.lib.entry\`, HTML \`<script src>\` | Packages loaded by \`vite.config.*\` |
| webpack / rspack | \`webpack.config.*\`<br />\`rspack.config.*\` | \`entry\` (strings, arrays, objects, \`import\`), resolved local paths in \`ProvidePlugin\`, relative \`babel-loader\` \`presets\`, \`plugins\` and \`extends\` | \`module.rules[].loader\`, \`use\`, \`oneOf\`, nested \`rules\`, \`babel-loader\` \`options\`/\`query\`, \`ProvidePlugin\` packages and loaders |
| next | \`next.config.*\` | \`images.loaderFile\` | \`transpilePackages\`, \`serverExternalPackages\`, \`experimental.swcPlugins\` |
| rollup / rolldown | \`rollup.config.*\`<br />\`rolldown.config.*\` | \`input\`, relative paths in \`@rollup/plugin-babel\` / \`rollup-plugin-babel\` options | Packages imported by the config file, \`@rollup/plugin-babel\` / \`rollup-plugin-babel\` \`presets\`, \`plugins\` and \`extends\` |
| tsup / tsdown | \`tsup.config.*\`<br />\`tsdown.config.*\` | \`entry\` | Packages imported by the config file |
| drizzle | \`drizzle.config.*\` | \`schema\` | Packages imported by the config file |
| wrangler | \`wrangler.json\`<br />\`wrangler.jsonc\`<br />\`wrangler.toml\` | \`main\`, \`env.*.main\` | – |
| vercel | \`vercel.json\` | – | Packages and binaries used in \`buildCommand\`, \`installCommand\`, \`devCommand\` |
| jest | \`jest.config.*\`<br />\`package.json#jest\` | Relative and \`<rootDir>\` paths in setup, transform, environment, reporters, serializers, \`moduleNameMapper\` (including inline \`projects\` objects) | Bare package names in those fields, \`testEnvironment: "jsdom"\` |
| vitest | \`vitest.config.*\`<br />\`vitest.workspace.*\`<br />\`vite.config.*#test\` | Relative paths in \`setupFiles\`, \`globalSetup\`, \`environment\`, \`reporters\`, \`runner\`, \`sequence.sequencer\`, \`snapshotSerializers\`, \`coverage.customProviderModule\` (including inline \`projects\`/\`workspace\` objects) | Bare package names in those fields, \`environment\`, \`coverage.provider\`, \`browser.provider\` |
| playwright | \`playwright.config.*\` | \`globalSetup\`, \`globalTeardown\`, \`testDir\`, \`projects[].testDir\`, relative \`reporter\` paths | Custom \`reporter\` packages |
| cypress | \`cypress.config.*\` | \`e2e\` and \`component\` \`specPattern\`, \`supportFile\`, \`indexHtmlFile\` | Packages imported by \`cypress.config.*\` |
| storybook | \`.storybook/main.*\` | \`stories\`, relative \`addons\`, \`framework\` and \`core.builder\` paths | \`addons\`, \`framework\`, \`core.builder\` |
| babel | \`babel.config.*\`<br />\`.babelrc*\`<br />\`package.json#babel\` | Relative \`presets\`, \`plugins\` and \`extends\` paths (including \`env\` and \`overrides\`) | \`presets\`, \`plugins\` (with Babel shorthand resolution) and \`extends\` |
| eslint | \`eslint.config.*\`<br />\`.eslintrc*\` | Relative \`babelOptions\` \`presets\`, \`plugins\` and \`extends\` paths | \`extends\`, \`plugins\`, \`parser\`, \`parserOptions\` (\`parser\`, \`templateTokenizer\`, \`babelOptions\`), \`settings["import/resolver"]\`, \`settings["import-x/resolver"]\`, \`import-x\` TypeScript preset (including \`overrides\`, \`FlatCompat\` calls and ESLint shorthand resolution) |
| tailwindcss | \`tailwind.config.*\` | – | \`plugins\`, \`presets\` |
| postcss | \`postcss.config.*\` | – | \`plugins\` |
| prettier | \`prettier.config.*\`<br />\`.prettierrc*\` | – | \`plugins\` |
| stylelint / commitlint | \`stylelint.config.*\` / \`.stylelintrc*\`<br />\`commitlint.config.*\` / \`.commitlintrc*\` | – | \`extends\`, \`plugins\` |
| nuxt / astro / sveltekit / rsbuild | \`nuxt.config.*\`<br />\`astro.config.*\`<br />\`svelte.config.*\`<br />\`rsbuild.config.*\` | – | \`modules\`, \`extends\` (Nuxt) and static config imports |
| typescript | \`tsconfig.json\`<br />\`tsconfig.*.json\`<br />Local relative \`extends\` targets | – | \`extends\`, \`types\`, \`plugins\`, \`jsxImportSource\` |
`;
write(join(rulesDir, "index.mdx"), index);

for (const r of rules) {
  const default_ = level(r.category);
  write(
    join(rulesDir, `${r.name}.mdx`),
    `---
title: ${yaml(r.name)}
description: ${yaml(firstSentence(r.docs))}
---

${GENERATED("rule-docs", source)}
# ${r.name}

Category: [${r.category}](/reference/rules#${r.category}). Default: ${default_ === "off" ? "off" : `\`${default_}\``}. Fixable: ${fixableLabel(r)}. Since: ${r.version}.

${body(r.docs)}

## Configure the rule

\`\`\`json
${configExample(r)}
\`\`\`

${optionsText(r.docs)}
`,
  );
}

const items = categories.map((cat) => ({
  text: capitalize(cat),
  collapsed: true,
  items: byCategory.get(cat).map((r) => ({ text: r.name, link: `/reference/rules/${r.name}` })),
}));
write(
  join(out, "rules-sidebar.generated.ts"),
  `// generated by \`just rule-docs\` from ${source}; do not edit
export const rulesSidebar = ${JSON.stringify(items, null, 2)};
`,
);
