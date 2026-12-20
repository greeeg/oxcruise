// Composable TypeScript configuration presets for `oxcruise.config.ts`.
// Zero runtime overhead: each helper returns a plain `OxcruiseConfigInput` fragment
// usable directly in `extends: [...]`.

import type { LayerDefault } from "./config.generated.ts";
import type { OxcruiseConfigInput } from "./package/define.ts";

export interface LayeredPresetOptions {
  /** Ordered map of layer name to glob(s), from highest to lowest layer. */
  layers: Record<string, string | readonly string[]>;
  /** Allowed dependency targets per layer. */
  allow: Record<string, string | readonly string[]>;
  /** Severity for the `layers` rule (default: `"error"`). */
  level?: "error" | "warn";
  /** Default policy for unlisted layers and unmatched local modules (`"allow"`, `"disallow"`, or `"strict"`). */
  default?: LayerDefault;
  /** Globs of unlayered local modules excluded from `default: "disallow"` and `"strict"` checks. */
  ignore?: string | readonly string[];
}

/** Enforce a layered architecture using the built-in `layers` rule. */
export function layeredPreset(options: LayeredPresetOptions): OxcruiseConfigInput {
  return {
    rules: {
      layers: {
        level: options.level ?? "error",
        layers: options.layers,
        allow: options.allow,
        ...(options.default !== undefined ? { default: options.default } : {}),
        ...(options.ignore !== undefined ? { ignore: options.ignore } : {}),
      },
    },
  };
}

export interface FeatureSlicedPresetOptions {
  /** Root directory containing the FSD layers (default: `"src"`). */
  root?: string;
  /** Severity for architecture rules (default: `"error"`). */
  level?: "error" | "warn";
  /** Default policy for unlisted layers and unmatched local modules (`"allow"`, `"disallow"`, or `"strict"`). */
  default?: LayerDefault;
  /** Globs of unlayered local modules excluded from `default: "disallow"` and `"strict"` checks. */
  ignore?: string | readonly string[];
}

/** Feature-Sliced Design preset (`app` -> `pages` -> `widgets` -> `features` -> `entities` -> `shared`) with cross-slice isolation. */
export function featureSlicedPreset(options: FeatureSlicedPresetOptions = {}): OxcruiseConfigInput {
  const root = (options.root ?? "src").replace(/\/+$/, "");
  const level = options.level ?? "error";
  return {
    rules: {
      layers: {
        level,
        layers: {
          app: `${root}/app/**`,
          pages: `${root}/pages/**`,
          widgets: `${root}/widgets/**`,
          features: `${root}/features/**`,
          entities: `${root}/entities/**`,
          shared: `${root}/shared/**`,
        },
        allow: {
          app: ["pages", "widgets", "features", "entities", "shared"],
          pages: ["widgets", "features", "entities", "shared"],
          widgets: ["features", "entities", "shared"],
          features: ["entities", "shared"],
          entities: ["shared"],
          shared: [],
        },
        ...(options.default !== undefined ? { default: options.default } : {}),
        ...(options.ignore !== undefined ? { ignore: options.ignore } : {}),
      },
    },
    forbid: [
      {
        name: "fsd-isolate-features",
        level,
        message: "Feature slices cannot import from other feature slices",
        from: `${root}/features/{slice}/**`,
        to: [`${root}/features/**`, `!${root}/features/{slice}/**`],
      },
      {
        name: "fsd-isolate-entities",
        level,
        message: "Entity slices cannot import from other entity slices",
        from: `${root}/entities/{slice}/**`,
        to: [`${root}/entities/**`, `!${root}/entities/{slice}/**`],
      },
    ],
  };
}

export interface HexagonalPresetOptions {
  /** Root directory containing `domain`, `application`, and `infrastructure` (default: `"src"`). */
  root?: string;
  /** Severity for architecture rules (default: `"error"`). */
  level?: "error" | "warn";
  /** Default policy for unlisted layers and unmatched local modules (`"allow"`, `"disallow"`, or `"strict"`). */
  default?: LayerDefault;
  /** Globs of unlayered local modules excluded from `default: "disallow"` and `"strict"` checks. */
  ignore?: string | readonly string[];
}

/** Hexagonal / Clean Architecture preset (`domain` <- `application` <- `infrastructure` / `adapters`). */
export function hexagonalPreset(options: HexagonalPresetOptions = {}): OxcruiseConfigInput {
  const root = (options.root ?? "src").replace(/\/+$/, "");
  const level = options.level ?? "error";
  return {
    rules: {
      layers: {
        level,
        layers: {
          domain: `${root}/domain/**`,
          application: `${root}/application/**`,
          adapters: [`${root}/adapters/**`, `${root}/infrastructure/**`],
        },
        allow: {
          domain: [],
          application: ["domain"],
          adapters: ["application", "domain"],
        },
        ...(options.default !== undefined ? { default: options.default } : {}),
        ...(options.ignore !== undefined ? { ignore: options.ignore } : {}),
      },
    },
  };
}

export interface MonorepoStrictPresetOptions {
  /** Severity for workspace hygiene rules (default: `"error"`). */
  level?: "error" | "warn";
}

/** Strict workspace preset: prevents circular dependencies, undeclared/dev packages, and cross-package private imports. */
export function monorepoStrictPreset(
  options: MonorepoStrictPresetOptions = {},
): OxcruiseConfigInput {
  const level = options.level ?? "error";
  return {
    categories: {
      correctness: "error",
      suspicious: level,
    },
    rules: {
      "circular-dependencies": level,
      "undeclared-packages": level,
      "dev-dependencies-in-production": level,
      "dependencies-on-tests": level,
      "package-exports": level,
    },
  };
}

export interface BulletproofPresetOptions {
  /** Root directory containing `app`, `features`, and shared folders (default: `"src"`). */
  root?: string;
  /** Severity for architecture rules (default: `"error"`). */
  level?: "error" | "warn";
  /** Default policy for unlisted layers and unmatched local modules (`"allow"`, `"disallow"`, or `"strict"`). */
  default?: LayerDefault;
  /** Globs of unlayered local modules excluded from `default: "disallow"` and `"strict"` checks. */
  ignore?: string | readonly string[];
}

/** Bulletproof React architecture preset: unidirectional flow (`shared` <- `features` <- `app`) with feature slice isolation. */
export function bulletproofPreset(options: BulletproofPresetOptions = {}): OxcruiseConfigInput {
  const root = (options.root ?? "src").replace(/\/+$/, "");
  const level = options.level ?? "error";
  return {
    rules: {
      layers: {
        level,
        layers: {
          app: `${root}/app/**`,
          features: `${root}/features/{feature}/**`,
          shared: [
            `${root}/components/**`,
            `${root}/hooks/**`,
            `${root}/lib/**`,
            `${root}/utils/**`,
            `${root}/types/**`,
            `${root}/config/**`,
            `${root}/stores/**`,
            `${root}/testing/**`,
          ],
        },
        allow: {
          app: ["features", "shared"],
          features: ["shared"],
          shared: [],
        },
        isolate: ["features"],
        ...(options.default !== undefined ? { default: options.default } : {}),
        ...(options.ignore !== undefined ? { ignore: options.ignore } : {}),
      },
    },
  };
}

export interface DeepModulesPresetOptions {
  /** Severity for architecture rules (default: `"warn"`). */
  level?: "error" | "warn";
  /** Maximum outgoing dependencies per module (default: `12`). */
  maxFanOut?: number;
}

/** Deep-modules preset: discourages shallow barrel files, high fan-out hubs, and circular dependencies. */
export function deepModulesPreset(options: DeepModulesPresetOptions = {}): OxcruiseConfigInput {
  const level = options.level ?? "warn";
  return {
    rules: {
      "circular-dependencies": level,
      "barrel-files": level,
      coupling: {
        level,
        maxFanOut: options.maxFanOut ?? 12,
      },
    },
  };
}
