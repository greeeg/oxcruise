export { defineConfig, definePlugin } from "./package/define.ts";
export { cruise, CruiseResult, ModuleHandle } from "./cruise.ts";
export type { CruiseOptions, CruiseRules } from "./cruise.ts";
export type {
  AliasedPlugin,
  Case,
  CircularFolder,
  ConventionFilter,
  DepSectionName,
  DuplicateExports,
  FolderStructureFolder,
  ForbidRule,
  JsPlugin,
  Level,
  MemberFilter,
  MemberKinds,
  Override,
  OxcruiseConfig,
  Relation,
  ResolveSection,
  RuleEntry,
  Rules,
  ToCondition,
  ToSpec,
  VisibilityFolder,
} from "./config.generated.ts";
export type * from "./plugins/types.ts";
