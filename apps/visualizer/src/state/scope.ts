import type { Model } from "../data/model";
import { shortestPath } from "../graph/analysis";
import type { ViewState } from "./state";

/** What the focus of a view state limits the graph to. */
export interface ScopeInfo {
  /** The focused folder or module; `undefined` for the whole project. */
  focus?: number;
  /** The violation cycle to show, with a module focus. */
  cycle: number[];
  /** Non-cyclic dependency path (reachability violation or interactive A → B shortest path). */
  chain: number[];
  /** Highlighted directory ids for a folder-cycle violation on the map. */
  folderCycle: number[];
  /** Selected violation index, when valid. */
  violationIndex?: number;
}

export function scopeInfo(model: Model, s: ViewState): ScopeInfo {
  const node = s.focus ? model.nodeByPath(s.focus) : -1;
  const focus = node > 0 ? node : undefined;
  const violationIndex =
    s.vidx !== undefined && s.vidx >= 0 && s.vidx < model.data.violations.length
      ? s.vidx
      : undefined;
  const violation =
    violationIndex !== undefined ? model.data.violations[violationIndex] : undefined;

  // Interactive shortest-path mode (`path=from>to`)
  if (s.path) {
    const [fromPath, toPath] = s.path.split(">");
    const fromMod = fromPath ? model.moduleByPath(fromPath) : -1;
    const toMod = toPath ? model.moduleByPath(toPath) : -1;
    if (fromMod >= 0 && toMod >= 0) {
      const res = shortestPath(model, fromMod, toMod, { types: s.types });
      return {
        focus: model.nodeOfMod(fromMod),
        cycle: [],
        chain: res ? res.modules : [],
        folderCycle: [],
        violationIndex,
      };
    }
  }

  if (violation) {
    if (violation.kind === "cycle" && violation.dirs?.length) {
      return {
        focus,
        cycle: [],
        chain: [],
        folderCycle: violation.dirs,
        violationIndex,
      };
    }
    if (violation.kind === "reachability" && violation.path?.length) {
      return {
        focus:
          focus ?? (violation.from !== undefined ? model.nodeOfMod(violation.from) : undefined),
        cycle: [],
        chain: violation.path,
        folderCycle: [],
        violationIndex,
      };
    }
    if (violation.kind === "cycle" && violation.path?.length) {
      return {
        focus:
          focus ?? (violation.from !== undefined ? model.nodeOfMod(violation.from) : undefined),
        cycle: violation.path,
        chain: [],
        folderCycle: [],
        violationIndex,
      };
    }
  }

  return { focus, cycle: [], chain: [], folderCycle: [], violationIndex };
}

/** The state change that limits the graph to `node` (a folder or module), or to the project for `null`. */
export function focusPatch(
  model: Model,
  node: number | null,
  extra: Partial<ViewState> = {},
): Partial<ViewState> {
  if (node === null || node <= 0) {
    return {
      view: "graph",
      focus: undefined,
      vidx: undefined,
      path: undefined,
      link: undefined,
      box: undefined,
      ...extra,
    };
  }
  const path = model.path(node);
  return {
    view: "graph",
    focus: path,
    sel: path,
    link: undefined,
    box: undefined,
    vidx: undefined,
    path: undefined,
    ...extra,
  };
}
