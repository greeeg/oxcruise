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
    app.textContent =
      "OXCRUISE_DATA is missing or could not be read. Run `oxcruise --visualize` again.";
    return;
  }
  if (data.version !== 4) {
    app.textContent = `This report has data version ${data.version}, and the viewer reads version 4.`;
    return;
  }
  const model = new Model(data);
  const tip = new Tooltip();
  const toast = new Toast();
  let state: ViewState = parseHash(location.hash);
  let lastHash = location.hash;
  const format = (s: ViewState) => formatHash(s, (p) => model.moduleByPath(p) >= 0);

  const nav: Nav = {
    state: () => state,
    go(patch, replace = false) {
      const next = { ...state, ...patch };
      const hash = format(next);
      if (hash === lastHash) return;
      lastHash = hash;
      try {
        if (replace) history.replaceState(null, "", hash);
        else history.pushState(null, "", hash);
      } catch {
        // Sandboxed iframes (e.g. GitHub PR Artifacts) forbid history.pushState on opaque origins.
      }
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
      "metric-secondary",
      () => nav.go({ view: "insights" }),
    ),
    metricChip(
      "link",
      formatNumber(summary.totalDependencies),
      `${formatNumber(summary.totalDependencies)} dependencies — open Graph`,
      "metric-secondary",
      () => nav.go({ view: "graph" }),
    ),
    metricChip(
      "error",
      formatNumber(summary.error),
      `${formatNumber(summary.error)} error${summary.error === 1 ? "" : "s"} — filter Violations`,
      summary.error ? "sev-error" : "metric-secondary",
      () => nav.go({ view: "violations", sev: "error" }),
    ),
    metricChip(
      "warning",
      formatNumber(summary.warn),
      `${formatNumber(summary.warn)} warning${summary.warn === 1 ? "" : "s"} — filter Violations`,
      summary.warn ? "sev-warn" : "metric-secondary",
      () => nav.go({ view: "violations", sev: "warn" }),
    ),
  ];
  if (summary.suppressed > 0) {
    summaryChips.push(
      metricChip(
        "eyeOff",
        formatNumber(summary.suppressed),
        `${formatNumber(summary.suppressed)} suppressed violation${summary.suppressed === 1 ? "" : "s"}`,
        "muted metric-secondary",
      ),
    );
  }
  if (summary.baselined > 0) {
    summaryChips.push(
      metricChip(
        "bookmark",
        formatNumber(summary.baselined),
        `${formatNumber(summary.baselined)} baselined violation${summary.baselined === 1 ? "" : "s"}`,
        "muted metric-secondary",
      ),
    );
  }
  if (data.diff) {
    const df = data.diff;
    const blastTotal = df.addedModules + df.modifiedModules + df.impactedModules;

    const triggerParts: (Node | string)[] = [icon("gitBranch")];
    if (df.addedModules > 0) {
      triggerParts.push(
        el("span", { class: "diff-delta-added", text: `+${formatNumber(df.addedModules)}` }),
      );
    }
    if (df.removedModules > 0) {
      triggerParts.push(
        el("span", { class: "diff-delta-removed", text: `−${formatNumber(df.removedModules)}` }),
      );
    }
    if (df.modifiedModules > 0) {
      triggerParts.push(
        el("span", { class: "diff-delta-modified", text: `~${formatNumber(df.modifiedModules)}` }),
      );
    }
    triggerParts.push(
      el("span", { class: "diff-delta-sep", text: "·" }),
      el("span", { class: "diff-delta-blast", text: `⚡${formatNumber(blastTotal)}` }),
      icon("chevronDown"),
    );

    const diffTrigger = el(
      "button",
      {
        class: "chip metric-chip chip-btn diff-trigger",
        title: `Git diff: ${df.baseRef} (${df.baseSha}) → ${df.headLabel}`,
        attrs: { "aria-haspopup": "true", "aria-expanded": "false" },
      },
      triggerParts,
    );

    const popRows: HTMLElement[] = [
      el("div", { class: "diff-pop-refs" }, [
        el("div", { class: "diff-pop-label", text: "Git diff" }),
        el("div", { class: "diff-pop-refline mono" }, [
          el("span", { class: "diff-ref-base", text: `${df.baseRef} (${df.baseSha})` }),
          el("span", { class: "muted", text: " → " }),
          el("span", { class: "diff-ref-head", text: df.headLabel }),
        ]),
      ]),
      el("div", { class: "diff-pop-grid" }, [
        el("div", { class: "diff-stat" }, [
          el("span", { class: "diff-stat-lbl", text: "Added" }),
          el("b", { class: "diff-delta-added", text: `+${formatNumber(df.addedModules)}` }),
        ]),
        el("div", { class: "diff-stat" }, [
          el("span", { class: "diff-stat-lbl", text: "Removed" }),
          el("b", { class: "diff-delta-removed", text: `−${formatNumber(df.removedModules)}` }),
        ]),
        el("div", { class: "diff-stat" }, [
          el("span", { class: "diff-stat-lbl", text: "Modified" }),
          el("b", { class: "diff-delta-modified", text: `~${formatNumber(df.modifiedModules)}` }),
        ]),
        el("div", { class: "diff-stat" }, [
          el("span", { class: "diff-stat-lbl", text: "Blast radius" }),
          el("b", {
            class: "diff-delta-blast",
            text: `⚡ ${formatNumber(blastTotal)}`,
          }),
        ]),
      ]),
      el("div", { class: "diff-pop-meta muted small" }, [
        el("span", {
          text: `Transitive: ${formatNumber(df.impactedModules)} (depth ${formatNumber(df.maxBlastDepth)})`,
        }),
        el("span", {
          text: `Edges: +${formatNumber(df.addedEdges)} / −${formatNumber(df.removedEdges)}`,
        }),
        el("span", {
          text: `Violations: +${formatNumber(df.addedViolations)} new / −${formatNumber(df.resolvedViolations)} resolved`,
        }),
        ...(df.packageChanges?.length
          ? [
              el("span", {
                text: `Packages: ${formatNumber(df.packageChanges.length)} version change${df.packageChanges.length === 1 ? "" : "s"}`,
              }),
            ]
          : []),
      ]),
    ];

    const closePop = () => {
      diffPop.hidden = true;
      diffTrigger.classList.remove("on");
      diffTrigger.setAttribute("aria-expanded", "false");
    };

    const focusBtn = el("button", { class: "btn small-btn", text: "⚡ Blast radius" });
    focusBtn.addEventListener("click", () => {
      closePop();
      nav.go({ view: "graph", diffFocus: undefined });
    });
    const fullBtn = el("button", { class: "btn small-btn", text: "Full graph" });
    fullBtn.addEventListener("click", () => {
      closePop();
      nav.go({ view: "graph", diffFocus: false });
    });
    const insBtn = el("button", { class: "btn small-btn", text: "Insights" });
    insBtn.addEventListener("click", () => {
      closePop();
      nav.go({ view: "insights" });
    });
    const actionBtns: HTMLElement[] = [focusBtn, fullBtn, insBtn];
    if (df.addedViolations > 0) {
      const violBtn = el("button", {
        class: "btn small-btn",
        text: `+${formatNumber(df.addedViolations)} new viols`,
      });
      violBtn.addEventListener("click", () => {
        closePop();
        nav.go({ view: "violations", vdiff: "added" });
      });
      actionBtns.push(violBtn);
    }
    popRows.push(el("div", { class: "diff-pop-actions" }, actionBtns));

    const diffPop = el("div", { class: "diff-pop" }, popRows);
    diffPop.hidden = true;

    diffTrigger.addEventListener("click", (e) => {
      e.stopPropagation();
      const open = Boolean(diffPop.hidden);
      diffPop.hidden = !open;
      diffTrigger.classList.toggle("on", open);
      diffTrigger.setAttribute("aria-expanded", String(open));
    });
    diffPop.addEventListener("click", (e) => e.stopPropagation());
    document.addEventListener("click", () => {
      if (!diffPop.hidden) closePop();
    });
    window.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && !diffPop.hidden) closePop();
    });

    summaryChips.push(el("div", { class: "diff-menu-wrap" }, [diffTrigger, diffPop]));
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
  const narrow = window.innerWidth <= 960;
  if (narrow) {
    side.classList.add("collapsed");
    sideGrip.hidden = true;
  }

  treeToggle.addEventListener("click", () => {
    const collapsed = graph?.toggleTree() ?? false;
    treeToggle.classList.toggle("on", !collapsed);
  });
  let lastPanelKey = "";
  let pendingPanel: { key: string; target: PanelTarget } | null = null;
  const setSideOpen = (open: boolean) => {
    side.classList.toggle("collapsed", !open);
    sideGrip.hidden = !open;
    sideToggle.classList.toggle("on", open);
    if (open && pendingPanel && pendingPanel.key !== lastPanelKey) {
      lastPanelKey = pendingPanel.key;
      renderPanel(side, model, pendingPanel.target, nav);
    }
  };
  sideToggle.classList.toggle("on", !narrow);
  sideToggle.addEventListener("click", () => {
    setSideOpen(side.classList.contains("collapsed"));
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
    const hasExplicitSelection = Boolean(state.sel || state.link || state.box);
    if (hasExplicitSelection && side.classList.contains("collapsed") && window.innerWidth <= 960) {
      setSideOpen(true);
    } else if (!side.classList.contains("collapsed") && panelKey !== lastPanelKey) {
      lastPanelKey = panelKey;
      renderPanel(side, model, target, nav);
    }
    document.title = `oxcruise · ${TABS.find(([v]) => v === state.view)![1]}`;
  };

  window.addEventListener("popstate", () => {
    lastHash = location.hash;
    state = parseHash(location.hash);
    render();
  });
  window.addEventListener("hashchange", () => {
    lastHash = location.hash;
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
