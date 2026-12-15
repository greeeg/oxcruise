import "./app.css";
import { GraphPage } from "./views/pages";
import type { Members } from "./views/pages";
import { InsightsView } from "./views/insights";
import { Model } from "./data/model";
import type { Nav } from "./state/nav";
import { Palette } from "./views/palette";
import { renderPanel } from "./views/panel";
import type { LinkTarget, PanelTarget } from "./views/panel";
import { focusPatch } from "./state/scope";
import { DEFAULT_STATE, formatHash, parseHash } from "./state/state";
import type { View, ViewState } from "./state/state";
import type { VizData } from "./data/types";
import { el, formatNumber, icon, Toast, Tooltip } from "./ui/ui";
import { ViolationsView } from "./views/violations";

const TABS: [View, string][] = [
  ["graph", "Graph"],
  ["insights", "Insights"],
  ["violations", "Violations"],
];

function boot(): void {
  const app = document.getElementById("app")!;
  const data = (globalThis as { OXCRUISE_DATA?: VizData }).OXCRUISE_DATA;
  if (!data) {
    app.textContent = "data.js is missing or could not be read. Run `oxcruise --visualize` again.";
    return;
  }
  if (data.version !== 3) {
    app.textContent = `This site has data version ${data.version}, and the viewer reads version 3.`;
    return;
  }
  const model = new Model(data);
  const tip = new Tooltip();
  const toast = new Toast();
  let state: ViewState = parseHash(location.hash);
  const format = (s: ViewState) => formatHash(s, (p) => model.moduleByPath(p) >= 0);

  const nav: Nav = {
    state: () => state,
    go(patch, replace = false) {
      const next = { ...state, ...patch };
      const hash = format(next);
      if (hash === location.hash) return;
      if (replace) history.replaceState(null, "", hash);
      else history.pushState(null, "", hash);
      state = parseHash(hash);
      render();
    },
    focus(node, extra) {
      nav.go(focusPatch(model, node, extra));
    },
    toast: (text, action) => toast.show(text, action),
  };

  // Header & interactive icon metric chips with tooltips
  const { summary } = data;
  const metricChip = (
    ico: Parameters<typeof icon>[0],
    value: string,
    title: string,
    cls = "",
    onClick?: () => void,
  ) => {
    const tag = onClick ? "button" : "span";
    const c = el(
      tag,
      {
        class: `chip metric-chip ${cls}${onClick ? " chip-btn" : ""}`,
        title,
        attrs: { "aria-label": title },
      },
      [icon(ico), el("span", { text: value })],
    );
    if (onClick) c.addEventListener("click", onClick);
    return c;
  };

  const tabs = new Map<View, HTMLButtonElement>();
  const totalViols = summary.error + summary.warn;
  for (const [view, label] of TABS) {
    const children: (Node | string)[] = [label];
    if (view === "violations" && totalViols > 0) {
      children.push(
        el("span", {
          class: `tab-badge ${summary.error > 0 ? "sev-error" : "sev-warn"}`,
          text: formatNumber(totalViols),
        }),
      );
    }
    const b = el("button", { class: "tab" }, children);
    b.addEventListener("click", () => nav.go({ view }));
    tabs.set(view, b);
  }

  const palette = new Palette(model, (node) => nav.focus(node));

  const summaryChips: HTMLElement[] = [
    metricChip(
      "file",
      formatNumber(summary.totalModules),
      `${formatNumber(summary.totalModules)} modules — open Insights`,
      "",
      () => nav.go({ view: "insights" }),
    ),
    metricChip(
      "link",
      formatNumber(summary.totalDependencies),
      `${formatNumber(summary.totalDependencies)} dependencies — open Graph`,
      "",
      () => nav.go({ view: "graph" }),
    ),
    metricChip(
      "error",
      formatNumber(summary.error),
      `${formatNumber(summary.error)} error${summary.error === 1 ? "" : "s"} — filter Violations`,
      summary.error ? "sev-error" : "",
      () => nav.go({ view: "violations", sev: "error" }),
    ),
    metricChip(
      "warning",
      formatNumber(summary.warn),
      `${formatNumber(summary.warn)} warning${summary.warn === 1 ? "" : "s"} — filter Violations`,
      summary.warn ? "sev-warn" : "",
      () => nav.go({ view: "violations", sev: "warn" }),
    ),
  ];
  if (summary.suppressed > 0) {
    summaryChips.push(
      metricChip(
        "eyeOff",
        formatNumber(summary.suppressed),
        `${formatNumber(summary.suppressed)} suppressed violation${summary.suppressed === 1 ? "" : "s"}`,
        "muted",
      ),
    );
  }
  if (summary.baselined > 0) {
    summaryChips.push(
      metricChip(
        "bookmark",
        formatNumber(summary.baselined),
        `${formatNumber(summary.baselined)} baselined violation${summary.baselined === 1 ? "" : "s"}`,
        "muted",
      ),
    );
  }
  if (data.affected) {
    summaryChips.push(
      metricChip(
        "bolt",
        `${formatNumber(data.affected.changed)}/${formatNumber(data.affected.affected)}`,
        `Affected: ${formatNumber(data.affected.changed)} changed, ${formatNumber(data.affected.affected)} impacted — click to filter Graph`,
        "chip-affected",
        () => nav.go({ view: "graph", onlyAffected: true }),
      ),
    );
  }
  if (data.production) {
    summaryChips.push(
      el("span", {
        class: "chip chip-prod",
        text: "prod",
        title: "Production mode (--production)",
      }),
    );
  }
  if (data.warnings?.length) {
    summaryChips.push(
      metricChip(
        "warning",
        formatNumber(data.warnings.length),
        `${formatNumber(data.warnings.length)} config/engine note${data.warnings.length === 1 ? "" : "s"} — view in Insights`,
        "sev-warn",
        () => nav.go({ view: "insights" }),
      ),
    );
  }

  const treeToggle = el("button", { class: "btn icon-only", title: "Toggle folders sidebar" }, [
    icon("sidebarLeft"),
  ]);
  const sideToggle = el(
    "button",
    { class: "btn icon-only side-toggle", title: "Toggle details inspector" },
    [icon("sidebarRight")],
  );
  const header = el("header", {}, [
    el("h1", { text: "oxcruise" }),
    el("nav", { class: "tabs" }, [...tabs.values()]),
    palette.trigger,
    el("div", { class: "summary" }, summaryChips),
    el("div", { class: "panel-toggles" }, [treeToggle, sideToggle]),
  ]);

  const main = el("main", {});
  const stage = el("div", { class: "stage" });
  const sideGrip = el("div", { class: "side-grip", title: "Drag to resize inspector" });
  const side = el("aside", { class: "side" });

  treeToggle.addEventListener("click", () => {
    graph?.toggleTree();
  });
  let lastPanelKey = "";
  let pendingPanel: { key: string; target: PanelTarget } | null = null;
  sideToggle.addEventListener("click", () => {
    const collapsed = side.classList.toggle("collapsed");
    sideGrip.hidden = collapsed;
    if (!collapsed && pendingPanel && pendingPanel.key !== lastPanelKey) {
      lastPanelKey = pendingPanel.key;
      renderPanel(side, model, pendingPanel.target, nav);
    }
  });

  sideGrip.addEventListener("pointerdown", (e) => {
    sideGrip.setPointerCapture(e.pointerId);
    const move = (m: PointerEvent) => {
      const right = main.getBoundingClientRect().right;
      const w = Math.max(240, Math.min(640, right - m.clientX));
      side.style.width = `${w}px`;
    };
    const up = () => {
      sideGrip.removeEventListener("pointermove", move);
      sideGrip.removeEventListener("pointerup", up);
    };
    sideGrip.addEventListener("pointermove", move);
    sideGrip.addEventListener("pointerup", up);
  });

  main.append(stage, sideGrip, side);
  app.replaceChildren(header, main);

  const panes = new Map<View, HTMLElement>();
  for (const [view] of TABS) {
    const pane = el("div", { class: "pane" });
    pane.hidden = true;
    stage.append(pane);
    panes.set(view, pane);
  }

  let graph: GraphPage | null = null;
  let insights: InsightsView | null = null;
  let violations: ViolationsView | null = null;

  const render = () => {
    for (const [view, tab] of tabs) {
      tab.classList.toggle("active", view === state.view);
      panes.get(view)!.hidden = view !== state.view;
    }
    treeToggle.hidden = state.view !== "graph";
    tip.hide();
    const pane = panes.get(state.view)!;
    let shown: number | null = state.sel ? model.nodeByPath(state.sel) : null;
    let link: LinkTarget | undefined;
    let members: Members | undefined;
    switch (state.view) {
      case "graph":
        graph ??= new GraphPage(pane, model, nav, tip);
        graph.show();
        if (state.link) link = graph.linkTarget(state.link);
        shown ??= state.focus ? model.nodeByPath(state.focus) : null;
        members = state.box ? graph.members(state.box) : undefined;
        break;
      case "insights":
        insights ??= new InsightsView(pane, model, nav);
        insights.show();
        break;
      case "violations":
        violations ??= new ViolationsView(pane, model, nav);
        violations.show();
        break;
    }
    const target: PanelTarget = link
      ? { link }
      : members
        ? { members }
        : { node: shown !== null && shown >= 0 ? shown : null };
    const panelKey = [
      link
        ? `L:${state.link}:${link.membersS.length}:${link.membersT.length}`
        : members
          ? `M:${state.box}:${members.nodes.length}`
          : `N:${shown ?? ""}`,
      state.types,
      state.pkgs,
      (state.hide ?? []).join(","),
    ].join("|");
    pendingPanel = { key: panelKey, target };
    if (!side.classList.contains("collapsed") && panelKey !== lastPanelKey) {
      lastPanelKey = panelKey;
      renderPanel(side, model, target, nav);
    }
    document.title = `oxcruise · ${TABS.find(([v]) => v === state.view)![1]}`;
  };

  window.addEventListener("popstate", () => {
    state = parseHash(location.hash);
    render();
  });
  window.addEventListener("hashchange", () => {
    const next = parseHash(location.hash);
    if (format(next) !== format(state)) {
      state = next;
      render();
    }
  });
  window.addEventListener("keydown", (e) => {
    const t = e.target;
    if (
      palette.isOpen ||
      t instanceof HTMLInputElement ||
      t instanceof HTMLSelectElement ||
      t instanceof HTMLTextAreaElement
    )
      return;
    if (!e.ctrlKey && !e.metaKey && !e.altKey) {
      if (e.key === "i" || e.key === "I") {
        e.preventDefault();
        nav.go({ view: "insights" });
        return;
      }
      if (e.key === "v" || e.key === "V") {
        e.preventDefault();
        nav.go({ view: "violations" });
        return;
      }
    }
    if (state.view === "graph" && graph?.onKey(e)) e.preventDefault();
  });

  if (!location.hash) state = { ...DEFAULT_STATE };
  render();
}

boot();
