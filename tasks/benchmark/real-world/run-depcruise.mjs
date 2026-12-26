// Thin wrapper around dependency-cruiser's programmatic `cruise()` API.
// Used when running on odd-numbered Node releases (e.g. Node 25) rejected by
// dependency-cruiser's CLI version check, while keeping the exact same config and JSON output.

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { cruise } from "../node_modules/dependency-cruiser/src/main/index.mjs";

const args = process.argv.slice(2);
const cfgIdx = args.indexOf("--config");
if (cfgIdx === -1 || !args[cfgIdx + 1]) {
  console.error("usage: node run-depcruise.mjs --config <path> <entries...>");
  process.exit(2);
}
const cfgPath = resolve(args[cfgIdx + 1]);
const entries = args.filter((_, i) => i !== cfgIdx && i !== cfgIdx + 1);
const cfg = JSON.parse(readFileSync(cfgPath, "utf8"));

let tsConfigObj;
if (cfg.options?.tsConfig?.fileName) {
  tsConfigObj = JSON.parse(readFileSync(resolve(cfg.options.tsConfig.fileName), "utf8"));
}

const result = await cruise(
  entries,
  {
    ...(cfg.options ?? {}),
    outputType: "json",
    validate: true,
    ruleSet: {
      forbidden: cfg.forbidden ?? [],
      allowed: cfg.allowed,
      required: cfg.required,
    },
  },
  undefined,
  tsConfigObj,
);

const output = typeof result.output === "string" ? result.output : JSON.stringify(result.output);
process.exitCode = result.exitCode ?? 0;
process.stdout.write(output);
