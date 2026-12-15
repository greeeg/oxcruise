import type { Direction } from "../graph/logic";

export type View = "graph" | "insights" | "violations";
export type ColorMode = "default" | "violations" | "instability" | "layer" | "affected";
export type GroupBy = "rule" | "folder" | "file";

/** Everything the URL hash remembers, so a link restores the view. */
export interface ViewState {
  view: View;
  /** Graph: the folders and modules that are hidden (node ids). */
  hide?: number[];
  /** Graph: the folder or module the picture is limited to. */
  focus?: string;
  /** Graph, module focus: how far the neighbourhood reaches, and in which direction. */
  hops: number;
  dir: Direction;
  /** Graph: show the packages (the `(external)` folder). */
  pkgs: boolean;
  /** Graph: show the type-only dependencies. */
  types: boolean;
  /** Graph: box color overlay mode. */
  color: ColorMode;
  /** Graph: filter to affected/changed modules only (when `--affected` ran). */
  onlyAffected: boolean;
  /** Graph: interactive shortest path `fromPath>toPath`. */
  path?: string;
  /** The node in the side panel. */
  sel?: string;
  /** Graph: the link in the side panel, as `from>to` (paths or `box:id`). */
  link?: string;
  /** Graph: a pseudo-box or folded row whose members the side panel lists. */
  box?: string;
  /** Graph: selected violation index for cycle / reachability / folder-cycle highlight and Prev/Next triage. */
  vidx?: number;
  /** Violations: filters. */
  rule?: string;
  sev?: string;
  q?: string;
  kind?: string;
  pkg?: string;
  group?: GroupBy;
  fixable?: boolean;
}

export const DEFAULT_STATE: ViewState = {
  view: "graph",
  hops: 2,
  dir: "both",
  pkgs: true,
  types: true,
  color: "default",
  onlyAffected: false,
};

const VIEWS: View[] = ["graph", "insights", "violations"];
const DIRECTIONS: Direction[] = ["imports", "importers", "both"];
const COLORS: ColorMode[] = ["default", "violations", "instability", "layer", "affected"];
const GROUPS: GroupBy[] = ["rule", "folder", "file"];

/** `hasHops` tells whether a focus path is a module: only then do hops and direction matter. */
export function formatHash(s: ViewState, hasHops: (focus: string) => boolean = () => true): string {
  const p = new URLSearchParams();
  p.set("view", s.view);
  if (s.hide?.length) p.set("hide", s.hide.join(","));
  if (s.focus) {
    p.set("focus", s.focus);
    if (hasHops(s.focus)) {
      p.set("hops", String(s.hops));
      p.set("dir", s.dir);
    }
  }
  if (!s.pkgs) p.set("pkgs", "0");
  if (!s.types) p.set("types", "0");
  if (s.color && s.color !== "default") p.set("color", s.color);
  if (s.onlyAffected) p.set("affected", "1");
  if (s.path) p.set("path", s.path);
  if (s.sel) p.set("sel", s.sel);
  if (s.link) p.set("link", s.link);
  if (s.box) p.set("box", s.box);
  if (s.vidx !== undefined) p.set("vidx", String(s.vidx));
  if (s.rule) p.set("rule", s.rule);
  if (s.sev) p.set("sev", s.sev);
  if (s.q) p.set("q", s.q);
  if (s.kind) p.set("kind", s.kind);
  if (s.pkg) p.set("pkg", s.pkg);
  if (s.group && s.group !== "rule") p.set("group", s.group);
  if (s.fixable) p.set("fixable", "1");
  return `#${p.toString()}`;
}

function ids(value: string | null): number[] | undefined {
  if (value === null) return undefined;
  return value.split(",").filter(Boolean).map(Number).filter(Number.isInteger);
}

export function parseHash(hash: string): ViewState {
  const p = new URLSearchParams(hash.replace(/^#/, ""));
  const raw = p.get("view");
  // the Focus tab went into the Graph tab, and the Treemap tab into its map: old links keep working
  const view = (raw === "focus" || raw === "treemap" ? "graph" : raw) as View;
  const dir = p.get("dir") as Direction;
  const hops = Number(p.get("hops"));
  const color = p.get("color") as ColorMode;
  const group = p.get("group") as GroupBy;
  // legacy `#cycle=N` maps cleanly to `vidx=N`
  const rawVidx = p.get("vidx") ?? p.get("cycle");
  const hide = ids(p.get("hide"));
  return {
    view: VIEWS.includes(view) ? view : DEFAULT_STATE.view,
    hide: hide?.length ? hide : undefined,
    focus: p.get("focus") || (raw === "treemap" ? p.get("path") : null) || undefined,
    hops: hops >= 1 && hops <= 3 ? Math.floor(hops) : DEFAULT_STATE.hops,
    dir: DIRECTIONS.includes(dir) ? dir : DEFAULT_STATE.dir,
    pkgs: p.get("pkgs") !== "0",
    types: p.get("types") !== "0",
    color: COLORS.includes(color) ? color : "default",
    onlyAffected: p.get("affected") === "1",
    path: raw === "treemap" ? undefined : p.get("path") || undefined,
    sel: p.get("sel") || undefined,
    link: p.get("link") || undefined,
    box: p.get("box") || undefined,
    vidx: rawVidx !== null && Number.isInteger(Number(rawVidx)) ? Number(rawVidx) : undefined,
    rule: p.get("rule") || undefined,
    sev: p.get("sev") || undefined,
    q: p.get("q") || undefined,
    kind: p.get("kind") || undefined,
    pkg: p.get("pkg") || undefined,
    group: GROUPS.includes(group) ? group : undefined,
    fixable: p.get("fixable") === "1" ? true : undefined,
  };
}
