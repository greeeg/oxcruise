import { adviseCycleCut, blastRadius } from "../graph/analysis";
import type { BlastRadiusResult } from "../graph/analysis";
import { boundaryDeps, linkEdgesForMembers, modulesUnder } from "../graph/logic";
import type { Model } from "../data/model";
import type { Nav } from "../state/nav";
import {
  DIFF_ADDED,
  DIFF_IMPACTED,
  DIFF_MODIFIED,
  DIFF_REMOVED,
  EDGE_CIRCULAR,
  EDGE_DIFF_ADDED,
  EDGE_DIFF_REMOVED,
  EDGE_ERROR,
  EDGE_TYPE_ONLY,
  EDGE_WARN,
  EXP_JSDOC_IGNORE,
  EXP_JSDOC_INTERNAL,
  EXP_JSDOC_PUBLIC,
  EXP_NAMESPACE,
  EXP_REEXPORT,
  EXP_STAR,
  EXP_TYPE,
  EXP_USED,
  MOD_DEV_ENTRY,
  MOD_ENTRY,
  MOD_NOT_FOLLOWED,
  MOD_ORPHAN,
  MOD_PARSE_ERROR,
  MODULE_KIND_NAMES,
} from "../data/types";
import {
  copyText,
  el,
  formatNumber,
  icon,
  ignoreDirective,
  instabilityMeta,
  layerColor,
  nodeIcon,
} from "../ui/ui";
import { openViolationInGraph } from "./violations";

const LIST_LIMIT = 60;
const OPEN_LIMIT = 12;
const GROUP_LIMIT = 80;

const blastCache = new WeakMap<Model, Map<string, BlastRadiusResult>>();

function cachedBlastRadius(
  model: Model,
  cacheKey: string,
  types: boolean,
): BlastRadiusResult | undefined {
  return blastCache.get(model)?.get(`${cacheKey}|${types ? 1 : 0}`);
}

function computeAndCacheBlastRadius(
  model: Model,
  cacheKey: string,
  seedMods: readonly number[],
  types: boolean,
): BlastRadiusResult {
  let map = blastCache.get(model);
  if (!map) {
    map = new Map();
    blastCache.set(model, map);
  }
  const fullKey = `${cacheKey}|${types ? 1 : 0}`;
  let br = map.get(fullKey);
  if (!br) {
    br = blastRadius(model, seedMods, { types });
    map.set(fullKey, br);
  }
  return br;
}

export interface LinkTarget {
  labelS: string;
  labelT: string;
  pathS: string;
  pathT: string;
  nodeS: number;
  nodeT: number;
  membersS: number[];
  membersT: number[];
}

/** What the panel shows: a module or a folder, or the imports behind a link. */
export type PanelTarget =
  | { node: number | null }
  | { link: LinkTarget }
  | { members: { title: string; nodes: number[] } };

/** The side panel of a module, a folder or a link. */
export function renderPanel(host: HTMLElement, model: Model, target: PanelTarget, nav: Nav): void {
  host.replaceChildren();
  if ("link" in target) return linkPanel(host, model, target.link, nav);
  if ("members" in target) return membersPanel(host, model, target.members, nav);
  const node = target.node;
  if (node === null || node < 0) {
    host.append(
      el("p", { class: "muted", text: "Click a module, a folder or a line to see its details." }),
    );
    return;
  }
  if (model.isDir(node)) return folderPanel(host, model, node, nav);
  modulePanel(host, model, model.modOf(node), nav);
}

function row(label: string, value: string | Node): HTMLElement {
  return el("div", { class: "kv" }, [
    el("span", { class: "k", text: label }),
    typeof value === "string" ? el("span", { text: value }) : value,
  ]);
}

function nodeLink(model: Model, nav: Nav, node: number, text = model.path(node)): HTMLElement {
  const a = el("a", { class: "link", text, title: model.path(node), attrs: { href: "#" } });
  a.addEventListener("click", (e) => {
    e.preventDefault();
    nav.focus(node);
  });
  return a;
}

function pathLink(model: Model, nav: Nav, m: number): HTMLElement {
  return nodeLink(model, nav, model.nodeOfMod(m));
}

function button(text: string, run: () => void, title?: string): HTMLElement {
  const b = el("button", { class: "btn", text, title });
  b.addEventListener("click", run);
  return b;
}

function badge(text: string, cls = ""): HTMLElement {
  return el("span", { class: `badge ${cls}`, text });
}

function edgeBadges(model: Model, e: number): HTMLElement[] {
  const out: HTMLElement[] = [];
  if (e < 0) return out;
  const ed = model.edgeDiff(e);
  if (ed === EDGE_DIFF_ADDED) out.push(badge("+ Added", "ok"));
  else if (ed === EDGE_DIFF_REMOVED) out.push(badge("− Removed", "bad"));
  for (const label of model.edgeKindLabels(model.edgeKinds[e])) {
    out.push(badge(label));
  }
  const f = model.edgeFlags[e];
  if (f & EDGE_CIRCULAR) out.push(badge("cycle", "bad"));
  if (f & EDGE_ERROR) out.push(badge("error", "bad"));
  else if (f & EDGE_WARN) out.push(badge("warn", "warn"));
  return out;
}

function symbolPills(model: Model, e: number): HTMLElement | null {
  const syms = model.edgeSymbolNames(e);
  if (syms === null) return null;
  if (syms === "*") return el("span", { class: "sym-list muted small", text: "import *" });
  if (syms.length === 0) return null;
  const shown = syms.slice(0, 6).join(", ");
  const extra = syms.length > 6 ? ` +${formatNumber(syms.length - 6)}` : "";
  return el("span", { class: "sym-list muted small", text: `{ ${shown}${extra} }` });
}

function relative(model: Model, node: number, base: number): string {
  const path = model.path(node);
  const prefix = base > 0 ? `${model.dirPaths[base]}/` : "";
  return prefix && path.startsWith(prefix) ? path.slice(prefix.length) : path;
}

function group(summary: (Node | string)[], items: HTMLElement[], open: boolean): HTMLElement {
  const d = el("details", { class: "group" }, [
    el("summary", {}, summary),
    el(
      "ul",
      { class: "plain" },
      items.slice(0, LIST_LIMIT).map((i) => el("li", {}, [i])),
    ),
  ]);
  if (items.length > LIST_LIMIT) {
    d.append(
      el("p", {
        class: "muted small",
        text: `and ${formatNumber(items.length - LIST_LIMIT)} more`,
      }),
    );
  }
  d.open = open;
  return d;
}

function metricsCard(
  model: Model,
  nav: Nav,
  cacheKey: string,
  ca: number,
  ce: number,
  instability: number,
  getSeedMods: () => number[],
  autoOpenBlast = false,
): HTMLElement {
  const types = nav.state().types;
  const meta = instabilityMeta(instability);
  const meterCls = `meter-${meta.cls}`;
  const statusCls = meta.cls === "high" ? "bad" : meta.cls === "mid" ? "warn" : "ok";
  const brSummary = el("summary", { class: "br-summary" });
  const brBody = el("div", { class: "br-body" });

  const renderBr = (br: BlastRadiusResult) => {
    brSummary.replaceChildren(
      el("span", { text: "Blast radius: " }),
      el("b", { text: `${formatNumber(br.total)} transitive` }),
      el("span", {
        class: "muted small",
        text: ` (${formatNumber(br.direct)} direct, depth ${formatNumber(br.maxDepth)})`,
      }),
    );
    const bodyNodes: HTMLElement[] = [];
    if (br.total === 0) {
      bodyNodes.push(el("div", { class: "muted small", text: "No local modules depend on this." }));
    } else {
      if (br.affectedPackages.length > 0) {
        bodyNodes.push(
          el("div", {
            class: "muted small",
            text: `Packages: ${br.affectedPackages.join(", ")}`,
          }),
        );
      }
      if (br.topFolders.length > 0) {
        bodyNodes.push(
          el(
            "div",
            { class: "br-folders" },
            br.topFolders.slice(0, 6).map((tf) => {
              const dirPath = model.dirPaths[tf.dir] || "(root)";
              const b = el(
                "button",
                {
                  class: "btn small-btn br-folder-btn",
                  title: `${dirPath} · ${formatNumber(tf.count)}`,
                },
                [
                  el("span", { class: "br-folder-path", text: dirPath }),
                  el("span", { class: "br-folder-count muted", text: formatNumber(tf.count) }),
                ],
              );
              b.addEventListener("click", () => nav.focus(tf.dir));
              return b;
            }),
          ),
        );
      }
    }
    brBody.replaceChildren(...bodyNodes);
  };

  let loaded = false;
  const cached = cachedBlastRadius(model, cacheKey, types);
  if (cached) {
    loaded = true;
    renderBr(cached);
  } else {
    brSummary.replaceChildren(
      el("span", { text: "Blast radius " }),
      el("span", { class: "muted small", text: "· expand to calculate" }),
    );
  }

  const brDetails = el("details", { class: "br-details" }, [brSummary, brBody]);
  brDetails.addEventListener("toggle", () => {
    if (!loaded && brDetails.open) {
      loaded = true;
      renderBr(computeAndCacheBlastRadius(model, cacheKey, getSeedMods(), types));
    }
  });
  if (autoOpenBlast) {
    loaded = true;
    renderBr(computeAndCacheBlastRadius(model, cacheKey, getSeedMods(), types));
    brDetails.open = true;
  }

  return el("div", { class: "metrics-card" }, [
    el("div", { class: "metrics-row" }, [
      el("div", { class: "metric-box", title: "Number of modules that depend on this" }, [
        el("span", { class: "metric-lbl", text: "Incoming" }),
        el("b", { text: formatNumber(ca) }),
      ]),
      el("div", { class: "metric-box", title: "Number of modules this depends on" }, [
        el("span", { class: "metric-lbl", text: "Outgoing" }),
        el("b", { text: formatNumber(ce) }),
      ]),
    ]),
    el(
      "div",
      {
        class: "metric-instability",
        title:
          "Instability = Outgoing / (Incoming + Outgoing). 0% is a stable foundation; 100% depends only on others.",
      },
      [
        el("div", { class: "metric-inst-head" }, [
          el("span", { class: "metric-lbl", text: `Instability · ${formatNumber(meta.pct)}%` }),
          badge(meta.label, statusCls),
        ]),
        el("div", { class: "meter" }, [
          el("div", { class: `meter-fill ${meterCls}`, attrs: { style: `width:${meta.pct}%` } }),
        ]),
      ],
    ),
    brDetails,
  ]);
}

function violationCard(model: Model, nav: Nav, vi: number): HTMLElement {
  const v = model.data.violations[vi];
  const ruleName = model.data.rules[v.rule];
  const fromPath = v.from !== undefined ? model.modPaths[v.from] : (v.file ?? "");
  const loc = v.line ? `:${v.line}` : "";
  const copyLoc = el("button", { class: "btn small-btn", text: "Copy loc" });
  copyLoc.addEventListener("click", () => copyText(`${fromPath}${loc}`, nav, "Copied location"));
  const copyIgn = el("button", { class: "btn small-btn", text: "Copy ignore" });
  copyIgn.addEventListener("click", () =>
    copyText(ignoreDirective(ruleName, v.kind), nav, "Copied directive"),
  );
  const actions: HTMLElement[] = [copyLoc, copyIgn];
  if (v.path?.length || v.dirs?.length) {
    const showChain = el("button", {
      class: "btn small-btn",
      text: v.kind === "reachability" ? "Show path" : "Show cycle",
    });
    showChain.addEventListener("click", () => openViolationInGraph(model, nav, vi));
    actions.unshift(showChain);
  }
  const targetNodes: (Node | string)[] = [];
  if (v.to !== undefined) {
    targetNodes.push(" → ", pathLink(model, nav, v.to));
  } else if (v.toName) {
    targetNodes.push(` → ${v.toName}`);
  }

  const card = el("div", { class: "v-card" }, [
    el("div", { class: "v-card-head" }, [
      el("b", { class: `sev-${v.level}`, text: ruleName }),
      ...(loc ? [el("span", { class: "muted small", text: loc })] : []),
      ...(v.fixable ? [badge("fixable", "ok")] : []),
    ]),
    el("div", { class: "v-card-msg", text: v.message }),
    ...(targetNodes.length ? [el("div", { class: "small" }, targetNodes)] : []),
    el("div", { class: "v-card-actions" }, actions),
  ]);

  // Cycle-Breaking Advisor when this violation is a module cycle
  if (v.kind === "cycle" && v.path && v.path.length > 1) {
    const cuts = adviseCycleCut(model, v.path);
    if (cuts.length > 0) {
      const best = cuts[0];
      const cutEl = el("div", { class: "cut-advisor" }, [
        el("div", { class: "cut-title", text: "Suggested cycle cut:" }),
        el("div", { class: "small" }, [
          pathLink(model, nav, best.from),
          " → ",
          pathLink(model, nav, best.to),
        ]),
        el("div", { class: "muted small", text: best.reason }),
      ]);
      card.append(cutEl);
    }
  }
  return card;
}

/** The module pairs behind one line of the graph (supports normal nodes AND pseudo-boxes). */
function linkPanel(host: HTMLElement, model: Model, link: LinkTarget, nav: Nav): void {
  const edges = linkEdgesForMembers(model, link.membersS, link.membersT, !nav.state().types);
  const typeOnly = edges.filter((e) => model.edgeFlags[e] & EDGE_TYPE_ONLY).length;
  const linkViols = model.violationsOnEdges(edges);

  host.append(
    el("h2", { text: `${link.labelS} → ${link.labelT}` }),
    el("div", { class: "path", text: `${link.pathS} → ${link.pathT}` }),
    el("div", {
      text: `${formatNumber(edges.length)} import${edges.length === 1 ? "" : "s"}${typeOnly ? ` (${formatNumber(typeOnly)} type-only)` : ""}`,
    }),
  );

  const btns: HTMLElement[] = [];
  if (link.nodeS >= 0) {
    btns.push(
      button(model.isDir(link.nodeS) ? "◎ Focus source folder" : "◎ Focus source", () =>
        nav.focus(link.nodeS),
      ),
    );
  }
  if (link.nodeT >= 0) {
    btns.push(
      button(model.isDir(link.nodeT) ? "◎ Focus target folder" : "◎ Focus target", () =>
        nav.focus(link.nodeT),
      ),
    );
  }
  if (btns.length) host.append(el("div", { class: "buttons" }, btns));

  if (linkViols.length > 0) {
    host.append(
      el("section", { class: "link-viols" }, [
        el("h3", { text: `Violations on this link (${formatNumber(linkViols.length)})` }),
        ...linkViols.map((vi) => violationCard(model, nav, vi)),
      ]),
    );
  }

  const bySource = new Map<number, number[]>();
  for (const e of edges) {
    const list = bySource.get(model.edgeFrom[e]);
    if (list) list.push(e);
    else bySource.set(model.edgeFrom[e], [e]);
  }
  const sources = [...bySource].sort((a, b) => b[1].length - a[1].length);
  for (const [m, list] of sources.slice(0, GROUP_LIMIT)) {
    host.append(
      group(
        [
          pathLink(model, nav, m),
          el("span", { class: "muted", text: ` · ${formatNumber(list.length)}` }),
        ],
        list.map((e) => {
          const line = model.edgeLine[e];
          const syms = symbolPills(model, e);
          return el("div", { class: "dep-entry" }, [
            el("span", { class: "dep-row" }, [
              pathLink(model, nav, model.edgeTo[e]),
              ...(line ? [el("span", { class: "muted small", text: `:${line}` })] : []),
              ...edgeBadges(model, e),
            ]),
            ...(syms ? [syms] : []),
          ]);
        }),
        sources.length * 2 <= OPEN_LIMIT || list.length <= 3,
      ),
    );
  }
  if (sources.length > GROUP_LIMIT) {
    host.append(
      el("p", {
        class: "muted",
        text: `and ${formatNumber(sources.length - GROUP_LIMIT)} more modules`,
      }),
    );
  }
}

function section(title: string, count: number, items: HTMLElement[]): HTMLElement {
  const shown = items.slice(0, LIST_LIMIT);
  const more =
    items.length > shown.length
      ? [
          el("li", {
            class: "muted",
            text: `and ${formatNumber(items.length - shown.length)} more`,
          }),
        ]
      : [];
  return el("section", {}, [
    el("h3", { text: `${title} (${formatNumber(count)})` }),
    count === 0
      ? el("p", { class: "muted", text: "None" })
      : el("ul", { class: "plain" }, [...shown.map((i) => el("li", {}, [i])), ...more]),
  ]);
}

function membersPanel(
  host: HTMLElement,
  model: Model,
  members: { title: string; nodes: number[] },
  nav: Nav,
): void {
  const sorted = [...members.nodes].sort((a, b) => model.path(a).localeCompare(model.path(b)));
  const isUnchangedBox =
    nav.state().box === "unchanged" || nav.state().box === "unchanged-packages";
  host.append(
    el("h2", { text: members.title }),
    el("div", {
      class: "muted",
      text: `${formatNumber(sorted.length)} in all. Click one to focus it.`,
    }),
    ...(isUnchangedBox && model.hasDiff
      ? [
          el("div", { class: "actions" }, [
            button("Expand unchanged in graph", () =>
              nav.go({ diffFocus: false, box: undefined }, true),
            ),
          ]),
        ]
      : []),
    section(
      "Members",
      sorted.length,
      sorted.map((n) =>
        el("span", {}, [
          nodeLink(model, nav, n),
          model.isDir(n)
            ? el("span", { class: "muted", text: ` · ${formatNumber(model.dirModules[n])}` })
            : "",
        ]),
      ),
    ),
  );
}

interface ListRow {
  text: string;
  node: HTMLElement;
}

interface ListGroup {
  title: (Node | string)[];
  rows: ListRow[];
}

type DepTabId = "out" | "in" | "viols";
let depTab: DepTabId = "out";
const FILTER_LIMIT = 10;

function renderGroups(groups: ListGroup[], query: string): HTMLElement[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  const shown = groups
    .map((g) => ({
      title: g.title,
      rows: words.length ? g.rows.filter((r) => words.every((w) => r.text.includes(w))) : g.rows,
    }))
    .filter((g) => g.rows.length > 0);
  if (shown.length === 0) return [el("p", { class: "muted", text: "No match." })];
  const total = shown.reduce((n, g) => n + g.rows.length, 0);
  const open = words.length > 0 || total <= OPEN_LIMIT || shown.length === 1;
  const out = shown.slice(0, GROUP_LIMIT).map((g) =>
    group(
      [...g.title, el("span", { class: "pill", text: formatNumber(g.rows.length) })],
      g.rows.map((r) => r.node),
      open,
    ),
  );
  if (shown.length > GROUP_LIMIT) {
    out.push(
      el("p", { class: "muted", text: `and ${formatNumber(shown.length - GROUP_LIMIT)} more` }),
    );
  }
  return out;
}

interface DepTabSpec {
  id: DepTabId;
  label: string;
  count: number;
  groups?: () => ListGroup[];
  custom?: () => HTMLElement[];
}

function depBlock(tabs: DepTabSpec[], top: HTMLElement): HTMLElement {
  const bar = el("div", { class: "seg", attrs: { role: "tablist" } });
  const body = el("div", { class: "dep-body" });
  const buttons = new Map<DepTabId, HTMLButtonElement>();
  for (const t of tabs) {
    const b = el("button", { class: "seg-tab", attrs: { role: "tab" } }, [
      t.label,
      el("span", {
        class: `pill${t.id === "viols" && t.count > 0 ? " pill-bad" : ""}`,
        text: formatNumber(t.count),
      }),
    ]);
    b.addEventListener("click", () => {
      depTab = t.id;
      paint(true);
    });
    buttons.set(t.id, b);
    bar.append(b);
  }
  bar.addEventListener("keydown", (e) => {
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
    e.stopPropagation();
    e.preventDefault();
    const ids = tabs.map((t) => t.id);
    const cur = ids.indexOf(depTab);
    depTab = ids[(cur + (e.key === "ArrowRight" ? 1 : -1) + ids.length) % ids.length];
    paint(true);
    buttons.get(depTab)!.focus();
  });

  const paint = (exact = false) => {
    let tab = tabs.find((t) => t.id === depTab) ?? tabs[0];
    if (!exact && tab.count === 0) tab = tabs.find((t) => t !== tab && t.count > 0) ?? tab;
    for (const [id, b] of buttons) {
      b.classList.toggle("active", id === tab.id);
      b.setAttribute("aria-selected", String(id === tab.id));
      b.tabIndex = id === tab.id ? 0 : -1;
    }
    if (tab.count === 0) {
      body.replaceChildren(el("p", { class: "muted", text: "None" }));
      return;
    }
    if (tab.custom) {
      body.replaceChildren(...tab.custom());
      return;
    }
    const groups = tab.groups!();
    const list = el("div", { class: "dep-list" }, renderGroups(groups, ""));
    const tools = el("div", { class: "dep-tools" });
    const rows = groups.reduce((n, g) => n + g.rows.length, 0);
    if (rows > FILTER_LIMIT) {
      const filter = el("input", {
        class: "dep-filter",
        attrs: {
          type: "search",
          placeholder: `Filter ${formatNumber(rows)}…`,
          "aria-label": "Filter the list",
        },
      });
      filter.addEventListener("input", () =>
        list.replaceChildren(...renderGroups(groups, filter.value)),
      );
      filter.addEventListener("keydown", (e) => {
        if (e.key === "Escape" && filter.value) {
          e.stopPropagation();
          filter.value = "";
          list.replaceChildren(...renderGroups(groups, ""));
        }
      });
      tools.append(filter);
    }
    if (groups.length > 1) {
      const toggle = el("button", {
        class: "btn",
        text: "Expand all",
        title: "Open or close every group",
      });
      toggle.addEventListener("click", () => {
        const all = [...list.querySelectorAll("details")];
        const open = all.some((d) => !d.open);
        for (const d of all) d.open = open;
        toggle.textContent = open ? "Collapse all" : "Expand all";
      });
      tools.append(toggle);
    }
    body.replaceChildren(...(tools.childElementCount ? [tools] : []), list);
  };
  paint();
  top.append(bar);
  return el("section", { class: "deps" }, [body]);
}

function scopeButtons(model: Model, nav: Nav, node: number): HTMLElement {
  const hidden = new Set(nav.state().hide ?? []);
  const isHidden = hidden.has(node);
  const path = model.path(node);
  const btns: HTMLElement[] = [
    button(
      "◎ Focus",
      () => nav.focus(node),
      "Show what is in this folder, or the neighbourhood of this module (F)",
    ),
    button(
      isHidden ? "Show" : "⊘ Hide",
      () => {
        if (!hidden.delete(node)) hidden.add(node);
        nav.go({ view: "graph", hide: hidden.size ? [...hidden] : undefined }, true);
      },
      "Remove it from the graph (H)",
    ),
  ];
  if (!model.isDir(node)) {
    btns.push(
      button(
        "⇢ Trace",
        () => nav.go({ view: "graph", path: `${path}>` }),
        "Find shortest dependency path from this module",
      ),
    );
  }
  const copyBtn = el("button", { class: "btn icon-only", title: "Copy path" }, [icon("copy")]);
  copyBtn.addEventListener("click", () => copyText(path, nav, "Copied path"));
  btns.push(copyBtn);
  return el("div", { class: "buttons" }, btns);
}

function folderPanel(host: HTMLElement, model: Model, d: number, nav: Nav): void {
  const s = nav.state();
  const top = el("div", { class: "side-top" });
  host.append(top);
  top.append(
    el("h2", { class: "head" }, [icon("folder"), d === 0 ? "project" : model.name(d)]),
    el("div", { class: "path", text: model.dirPaths[d] || "." }),
    row("Modules", formatNumber(model.dirModules[d])),
    row(
      "Errors / Warnings",
      `${formatNumber(model.dirErrors[d])} / ${formatNumber(model.dirWarnings[d])}`,
    ),
  );
  const wp = model.workspacePkgOfNode(d);
  if (wp) top.append(row("Workspace", wp));
  const layerIdx = model.dirDominantLayer(d);
  if (layerIdx >= 0 && model.data.layers) {
    top.append(
      row(
        "Layer",
        el("span", { class: "layer-chip" }, [
          el("span", {
            class: "layer-swatch",
            attrs: { style: `background:${layerColor(layerIdx)}` },
          }),
          model.data.layers.names[layerIdx],
        ]),
      ),
    );
  }
  if (d > 0) top.append(scopeButtons(model, nav, d));
  if (d === 0) return;

  const hidden = new Set(s.hide ?? []);
  const deps = boundaryDeps(model, d, { types: s.types, pkgs: s.pkgs, hidden });
  const ce = deps.out.reduce((n, g) => n + g.edges.length, 0);
  const ca = deps.in.reduce((n, g) => n + g.edges.length, 0);
  const inst = ca + ce === 0 ? 0 : ce / (ca + ce);
  top.append(metricsCard(model, nav, `d:${d}`, ca, ce, inst, () => modulesUnder(model, d)));

  const spec = (id: "out" | "in", label: string, groups: typeof deps.out): DepTabSpec => ({
    id,
    label,
    count: groups.reduce((n, g) => n + g.edges.length, 0),
    groups: () =>
      groups.map((g) => {
        const base = model.isDir(g.node) ? g.node : model.parent(g.node);
        return {
          title: [nodeIcon(model, g.node), nodeLink(model, nav, g.node)],
          rows: g.edges.map((e) => {
            const from = model.nodeOfMod(model.edgeFrom[e]);
            const to = model.nodeOfMod(model.edgeTo[e]);
            const [fromBase, toBase] = id === "out" ? [d, base] : [base, d];
            const line = model.edgeLine[e];
            return {
              text: `${model.path(from)} ${model.path(to)}`.toLowerCase(),
              node: el("span", { class: "pair" }, [
                nodeLink(model, nav, from, relative(model, from, fromBase)),
                el("span", { class: "pair-to" }, [
                  "→ ",
                  nodeLink(model, nav, to, relative(model, to, toBase)),
                  ...(line ? [el("span", { class: "muted small", text: `:${line}` })] : []),
                  ...edgeBadges(model, e),
                ]),
              ]),
            };
          }),
        };
      }),
  });

  const dirViols = model.dirViolationList(d);
  host.append(
    depBlock(
      [
        spec("out", "Depends on", deps.out),
        spec("in", "Used by", deps.in),
        {
          id: "viols",
          label: "Violations",
          count: dirViols.length,
          custom: () => dirViols.slice(0, LIST_LIMIT).map((vi) => violationCard(model, nav, vi)),
        },
      ],
      top,
    ),
  );
}

/** Group edges by folder of the `other` module, preserving every edge (including multi-edges). */
function edgeGroups(
  model: Model,
  nav: Nav,
  edges: number[],
  otherOf: (e: number) => number,
): ListGroup[] {
  const byDir = new Map<number, number[]>();
  for (const e of edges) {
    const other = otherOf(e);
    const d = model.modDir[other];
    const list = byDir.get(d);
    if (list) list.push(e);
    else byDir.set(d, [e]);
  }
  return [...byDir]
    .sort((a, b) => model.dirPaths[a[0]].localeCompare(model.dirPaths[b[0]]))
    .map(([dir, list]) => ({
      title: [icon("folder"), nodeLink(model, nav, dir, model.dirPaths[dir] || "(project root)")],
      rows: list.map((e) => {
        const other = otherOf(e);
        const node = model.nodeOfMod(other);
        const errors = model.modErrors[other];
        const line = model.edgeLine[e];
        const syms = symbolPills(model, e);
        return {
          text: `${model.modPaths[other]} ${model.edgeKindLabels(model.edgeKinds[e]).join(" ")}`.toLowerCase(),
          node: el("div", { class: "dep-entry" }, [
            el("span", { class: "dep-row" }, [
              nodeIcon(model, node),
              nodeLink(model, nav, node, model.data.modules.name[other]),
              ...(line ? [el("span", { class: "muted small", text: `:${line}` })] : []),
              ...edgeBadges(model, e),
              ...(errors
                ? [el("span", { class: "dot sev-error", title: `${formatNumber(errors)} errors` })]
                : []),
            ]),
            ...(syms ? [syms] : []),
          ]),
        };
      }),
    }));
}

function modulePanel(host: HTMLElement, model: Model, m: number, nav: Nav): void {
  const d = model.data;
  const s = nav.state();
  const top = el("div", { class: "side-top" });
  host.append(top);
  const mf = model.modFlags[m];
  const mDiff = model.modDiff(m);
  const mDepth = model.modDepth(m);
  const metaPills: HTMLElement[] = [];
  if (mDiff === DIFF_ADDED) metaPills.push(badge("+ Added", "ok"));
  else if (mDiff === DIFF_REMOVED) metaPills.push(badge("− Removed", "bad"));
  else if (mDiff === DIFF_MODIFIED) metaPills.push(badge("~ Modified", "warn"));
  else if (mDiff === DIFF_IMPACTED) {
    metaPills.push(
      badge(
        `⚡ Blast radius · ${formatNumber(Math.max(1, mDepth))} hop${mDepth === 1 ? "" : "s"}`,
        "warn",
      ),
    );
  }
  if (mf & MOD_ENTRY) metaPills.push(badge("entry", "ok"));
  if (mf & MOD_DEV_ENTRY) metaPills.push(badge("dev-entry"));
  if (mf & MOD_ORPHAN) metaPills.push(badge("orphan", "warn"));
  if (mf & MOD_PARSE_ERROR) metaPills.push(badge("parse error", "bad"));
  if (mf & MOD_NOT_FOLLOWED) metaPills.push(badge("not followed"));

  top.append(
    el("h2", { class: "head" }, [nodeIcon(model, model.nodeOfMod(m)), d.modules.name[m]]),
    el("div", { class: "path", text: model.modPaths[m] }),
    ...(metaPills.length ? [el("div", { class: "pill-row" }, metaPills)] : []),
    row("Kind", MODULE_KIND_NAMES[d.modules.kind[m]] ?? "local"),
  );
  if (d.modules.package[m] >= 0) {
    const pkgName = d.packages[d.modules.package[m]];
    top.append(row("Package", pkgName));
    const pc = model.packageChangeOf(pkgName);
    if (pc && (pc.fromVersion || pc.toVersion)) {
      top.append(
        row(
          "Version",
          el("span", {}, [
            `${pc.fromVersion ?? "new"} → ${pc.toVersion ?? "removed"} `,
            badge(
              pc.change,
              pc.change === "removed" ? "bad" : pc.change === "added" ? "ok" : "warn",
            ),
          ]),
        ),
      );
    }
  }
  const layerIdx = model.modLayer(m);
  if (layerIdx >= 0 && d.layers) {
    top.append(
      row(
        "Layer",
        el("span", { class: "layer-chip" }, [
          el("span", {
            class: "layer-swatch",
            attrs: { style: `background:${layerColor(layerIdx)}` },
          }),
          d.layers.names[layerIdx],
        ]),
      ),
    );
  }

  top.append(scopeButtons(model, nav, model.nodeOfMod(m)));

  const met = model.moduleMetrics(m, s.types);
  const autoOpenBlast = mDiff === DIFF_ADDED || mDiff === DIFF_MODIFIED;
  top.append(
    metricsCard(model, nav, `m:${m}`, met.ca, met.ce, met.instability, () => [m], autoOpenBlast),
  );

  const outEdges: number[] = [];
  for (let i = model.outStart[m]; i < model.outStart[m + 1]; i++) {
    const e = model.outEdge[i];
    if (!s.types && model.edgeFlags[e] & EDGE_TYPE_ONLY) continue;
    if (!s.pkgs && model.modKind[model.edgeTo[e]] !== 0) continue;
    outEdges.push(e);
  }
  const inEdges: number[] = [];
  for (let i = model.inStart[m]; i < model.inStart[m + 1]; i++) {
    const e = model.inEdge[i];
    if (!s.types && model.edgeFlags[e] & EDGE_TYPE_ONLY) continue;
    if (!s.pkgs && model.modKind[model.edgeFrom[e]] !== 0) continue;
    inEdges.push(e);
  }
  const violIds = model.violationsOf.get(m) ?? [];

  host.append(
    depBlock(
      [
        {
          id: "out",
          label: "Imports",
          count: outEdges.length,
          groups: () => edgeGroups(model, nav, outEdges, (e) => model.edgeTo[e]),
        },
        {
          id: "in",
          label: "Imported by",
          count: inEdges.length,
          groups: () => edgeGroups(model, nav, inEdges, (e) => model.edgeFrom[e]),
        },
        {
          id: "viols",
          label: "Violations",
          count: violIds.length,
          custom: () => violIds.map((vi) => violationCard(model, nav, vi)),
        },
      ],
      top,
    ),
  );

  const exports = d.exports?.[m];
  if (d.symbols && exports && exports.length > 0) {
    host.append(exportsSection(model, nav, m, exports));
  }
}

function exportsSection(
  model: Model,
  nav: Nav,
  m: number,
  exports: [string, number, number][],
): HTMLElement {
  const list = el("ul", { class: "plain export-list" });
  const renderList = (query: string) => {
    const q = query.trim().toLowerCase();
    const filtered = q ? exports.filter(([name]) => name.toLowerCase().includes(q)) : exports;
    const rows = filtered.slice(0, LIST_LIMIT).map(([name, flags, line]) => {
      const used = (flags & EXP_USED) !== 0;
      const tags: HTMLElement[] = [];
      if (flags & EXP_TYPE) tags.push(badge("type"));
      if (flags & EXP_REEXPORT) tags.push(badge("re-export"));
      if (flags & EXP_STAR) tags.push(badge("*"));
      if (flags & EXP_NAMESPACE) tags.push(badge("namespace"));
      if (flags & EXP_JSDOC_PUBLIC) tags.push(badge("@public", "ok"));
      if (flags & EXP_JSDOC_INTERNAL) tags.push(badge("@internal", "warn"));
      if (flags & EXP_JSDOC_IGNORE) tags.push(badge("@ignore"));
      if (!used) tags.push(badge("unused", "warn"));

      const importersBox = el("div", { class: "exp-importers" });
      importersBox.hidden = true;
      let loaded = false;

      const head = el(
        "div",
        {
          class: `exp-row clickable${used ? "" : " unused"}`,
          title: "Click to see who imports this export",
        },
        [
          el("span", { class: "exp-name", text: name }),
          ...(line ? [el("span", { class: "muted small", text: `:${line}` })] : []),
          ...tags,
        ],
      );
      head.addEventListener("click", () => {
        importersBox.hidden = !importersBox.hidden;
        if (!loaded && !importersBox.hidden) {
          loaded = true;
          const imps = model.importersOfExport(m, name);
          if (imps.length === 0) {
            importersBox.replaceChildren(
              el("div", { class: "muted small", text: "No direct importers found." }),
            );
          } else {
            importersBox.replaceChildren(
              ...imps.slice(0, 30).map((imp) => {
                const impLine = model.edgeLine[imp.edge];
                return el("div", { class: "exp-imp-row small" }, [
                  pathLink(model, nav, imp.from),
                  ...(impLine ? [el("span", { class: "muted", text: `:${impLine}` })] : []),
                  ...(imp.viaStar ? [badge("via *")] : []),
                ]);
              }),
              ...(imps.length > 30
                ? [
                    el("div", {
                      class: "muted small",
                      text: `and ${formatNumber(imps.length - 30)} more`,
                    }),
                  ]
                : []),
            );
          }
        }
      });
      return el("li", {}, [head, importersBox]);
    });
    if (filtered.length > LIST_LIMIT) {
      rows.push(
        el("li", {
          class: "muted small",
          text: `and ${formatNumber(filtered.length - LIST_LIMIT)} more`,
        }),
      );
    }
    list.replaceChildren(...rows);
  };
  renderList("");

  const children: HTMLElement[] = [el("h3", { text: `Exports (${formatNumber(exports.length)})` })];
  if (exports.length > 8) {
    const filter = el("input", {
      class: "dep-filter",
      attrs: { type: "search", placeholder: `Filter ${formatNumber(exports.length)} exports…` },
    });
    filter.addEventListener("input", () => renderList(filter.value));
    children.push(filter);
  }
  children.push(list);
  return el("section", { class: "exports-sec" }, children);
}
