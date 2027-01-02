import type { OxcruiseConfig } from "../config.generated.ts";
import type {
  FixKind,
  InferOptions,
  OptionsSchema,
  PluginDefinition,
  RuleContext,
  RuleVisitors,
} from "../plugins/types.ts";

/** Config input accepted by `defineConfig`: allows composing config objects in `extends`. */
export type OxcruiseConfigInput = Omit<OxcruiseConfig, "extends"> & {
  extends?: string | OxcruiseConfigInput | readonly (string | OxcruiseConfigInput)[];
};

/** Type-check an `oxcruise.config.ts` (object, or sync/async factory function). */
export function defineConfig<
  const T extends OxcruiseConfigInput | (() => OxcruiseConfigInput | Promise<OxcruiseConfigInput>),
>(config: T): T {
  return config;
}

/** Type-check a plugin module; the default export of a `jsPlugins` entry. */
export function definePlugin<const P extends PluginDefinition>(plugin: P): P {
  return plugin;
}

/** Type-check a plugin rule with strongly-inferred `ctx.options` from `meta.schema`. */
export function defineRule<const S extends OptionsSchema = Record<string, never>>(rule: {
  meta?: { docs?: string; fixable?: boolean; fixKind?: FixKind; schema?: S };
  create(context: RuleContext<InferOptions<S>>): RuleVisitors;
}): typeof rule {
  return rule;
}
