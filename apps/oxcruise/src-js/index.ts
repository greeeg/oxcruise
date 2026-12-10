export { defineConfig, definePlugin } from "./package/define.ts";
export { cruise, CruiseResult, ModuleHandle } from "./cruise.ts";
export type { CruiseOptions, CruiseRules } from "./cruise.ts";
export type {
  DuplicateExports,
  ForbidRule,
  Level,
  MemberFilter,
  Override,
  OxcruiseConfig,
  RuleEntry,
  Rules,
} from "./config.generated.ts";
export type * from "./plugins/types.ts";
