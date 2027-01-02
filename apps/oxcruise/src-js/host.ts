// The four callbacks the native `run()` calls back into.

import { loadJsConfig } from "./config.ts";
import type { LoadRequest, PluginRegistry } from "./plugins/load.ts";
import type { Graph, ReporterContext } from "./plugins/types.ts";

export interface Host {
  loadPlugin(request: string): Promise<string>;
  runRules(request: { graph: Uint8Array; rules: string; retainGraph?: boolean }): Promise<string>;
  renderReport(request: { name: string; resultJson: string; color?: boolean }): Promise<string>;
  loadJsConfig(path: string): Promise<string>;
}

export function createHost(): Host {
  let runtime: Promise<typeof import("./plugins/index.ts")> | undefined;
  let cachedRegistry: PluginRegistry | undefined;
  let lastCwd: string | undefined;
  let lastGraph: Graph | undefined;
  const plugins = async () => {
    runtime ??= import("./plugins/index.ts");
    const rt = await runtime;
    cachedRegistry ??= new rt.PluginRegistry();
    return { rt, registry: cachedRegistry };
  };

  return {
    async loadPlugin(request) {
      const { rt, registry } = await plugins();
      const parsed = JSON.parse(request) as LoadRequest;
      lastCwd = parsed.cwd;
      return JSON.stringify(await rt.loadPlugin(parsed, registry));
    },
    async runRules({ graph, rules, retainGraph }) {
      const { rt, registry } = await plugins();
      return rt.runRules(graph, rules, registry, (g) => {
        if (retainGraph !== false) lastGraph = g;
      });
    },
    async renderReport({ name, resultJson, color }) {
      const { registry } = await plugins();
      const context: ReporterContext = {
        ...(lastGraph !== undefined ? { graph: lastGraph } : {}),
        ...(lastCwd !== undefined ? { cwd: lastCwd } : {}),
        color: color ?? Boolean(process.stdout.isTTY && !process.env.NO_COLOR),
      };
      return String(await registry.reporter(name)(JSON.parse(resultJson), context));
    },
    loadJsConfig,
  };
}
