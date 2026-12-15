import type { Model } from "../data/model";
import {
  allCycles,
  blastRadius,
  couplingHotspots,
  layerMatrix,
  workspacePackageMatrix,
} from "../graph/analysis";
import type { Nav } from "../state/nav";
import { MOD_CHANGED, MOD_DEV_ENTRY, MOD_ENTRY } from "../data/types";
import { copyText, el, icon, instabilityMeta, layerColor } from "../ui/ui";

type HotspotTab = "hubs" | "fanout" | "instability" | "cycles" | "entries" | "orphans";

/** Architecture health overview: KPIs, alerts, PR impact, monorepo matrix, layers matrix, and hotspots. */
export class InsightsView {
  readonly root = el("div", { class: "insights" });
  private hotspotTab: HotspotTab = "hubs";
  private hotspotMinHeight = 0;
  private built = false;

  constructor(
    host: HTMLElement,
    private readonly model: Model,
    private readonly nav: Nav,
  ) {
    host.append(this.root);
  }

  show(): void {
    if (this.built) return;
    this.built = true;
    this.render();
  }

  private render(): void {
    const { model, nav } = this;
    const d = model.data;
    const s = d.summary;

    const cycles = allCycles(model, { types: true });
    const hotspots = couplingHotspots(model, { types: true, limit: 25 });
    let localCount = 0;
    let extCount = 0;
    let prodEntries = 0;
    let devEntries = 0;
    const changedMods: number[] = [];
    for (let m = 0; m < model.nMods; m++) {
      if (model.modKind[m] === 0) {
        localCount++;
        const f = model.modFlags[m];
        if (f & MOD_ENTRY) prodEntries++;
        if (f & MOD_DEV_ENTRY) devEntries++;
        if (f & MOD_CHANGED) changedMods.push(m);
      } else {
        extCount++;
      }
    }
    const fixableCount = d.violations.filter((v) => v.fixable).length;

    const sections: HTMLElement[] = [];

    // 1. Health KPI Cards
    const kpi = (label: string, value: string, sub: string, cls = "", onClick?: () => void) => {
      const card = el(
        "div",
        { class: `kpi-card${cls ? ` ${cls}` : ""}${onClick ? " clickable" : ""}` },
        [
          el("div", { class: "kpi-label", text: label }),
          el("div", { class: "kpi-value", text: value }),
          el("div", { class: "kpi-sub muted small", text: sub }),
        ],
      );
      if (onClick) card.addEventListener("click", onClick);
      return card;
    };

    const kpiGrid = el("div", { class: "kpi-grid" }, [
      kpi("Modules", String(s.totalModules), `${localCount} local · ${extCount} external`, "", () =>
        nav.go({ view: "graph" }),
      ),
      kpi("Dependencies", String(s.totalDependencies), `${d.packages.length} packages`, "", () =>
        nav.go({ view: "graph" }),
      ),
      kpi(
        "Errors",
        String(s.error),
        s.error === 0 ? "Clean" : "Click to triage",
        s.error > 0 ? "kpi-error" : "kpi-ok",
        () => nav.go({ view: "violations", sev: "error" }),
      ),
      kpi(
        "Warnings",
        String(s.warn),
        s.warn === 0 ? "None" : "Click to review",
        s.warn > 0 ? "kpi-warn" : "",
        () => nav.go({ view: "violations", sev: "warn" }),
      ),
      kpi(
        "Circular groups",
        String(cycles.length),
        cycles.length === 0 ? "Acyclic" : `Largest: ${cycles[0].modules.length} modules`,
        cycles.length > 0 ? "kpi-warn" : "kpi-ok",
        () => {
          this.hotspotTab = "cycles";
          this.paintHotspots(hotspotHost, hotspots, cycles);
          hotspotHost.scrollIntoView({ behavior: "smooth", block: "nearest" });
        },
      ),
      kpi(
        "Orphans",
        String(hotspots.orphans.length),
        hotspots.orphans.length === 0 ? "None" : "Unconnected modules",
        "",
        () => {
          this.hotspotTab = "orphans";
          this.paintHotspots(hotspotHost, hotspots, cycles);
          hotspotHost.scrollIntoView({ behavior: "smooth", block: "nearest" });
        },
      ),
      kpi(
        "Entry points",
        String(prodEntries + devEntries),
        `${prodEntries} prod · ${devEntries} dev`,
        "",
        () => {
          this.hotspotTab = "entries";
          this.paintHotspots(hotspotHost, hotspots, cycles);
          hotspotHost.scrollIntoView({ behavior: "smooth", block: "nearest" });
        },
      ),
      kpi(
        "Suppressed / Baselined",
        `${s.suppressed} / ${s.baselined}`,
        d.production ? "Production mode" : "Full workspace",
      ),
    ]);
    sections.push(el("section", { class: "ins-section" }, [kpiGrid]));

    // 2. Actionable Alerts Strip
    const alerts: HTMLElement[] = [];
    if (fixableCount > 0) {
      const copyBtn = el("button", { class: "btn small-btn", text: "Copy npx oxcruise --fix" });
      copyBtn.addEventListener("click", () =>
        copyText("npx oxcruise --fix", nav, "Copied command"),
      );
      const filterBtn = el("button", { class: "btn small-btn", text: "View fixable" });
      filterBtn.addEventListener("click", () => nav.go({ view: "violations", fixable: true }));
      alerts.push(
        el("div", { class: "alert-bar alert-info" }, [
          icon("bolt"),
          el("span", {
            text: `${fixableCount} violation${fixableCount === 1 ? "" : "s"} can be auto-fixed.`,
          }),
          el("div", { class: "alert-actions" }, [filterBtn, copyBtn]),
        ]),
      );
    }
    if (d.staleBaseline?.length) {
      const copyBtn = el("button", {
        class: "btn small-btn",
        text: "Copy --prune-baseline",
      });
      copyBtn.addEventListener("click", () =>
        copyText("npx oxcruise --prune-baseline .oxcruise-baseline.json", nav, "Copied command"),
      );
      alerts.push(
        el("div", { class: "alert-bar alert-warn" }, [
          icon("warning"),
          el("span", {
            text: `${d.staleBaseline.length} stale baseline entr${d.staleBaseline.length === 1 ? "y" : "ies"} no longer match any violation.`,
          }),
          el("div", { class: "alert-actions" }, [copyBtn]),
        ]),
      );
    }
    if (d.warnings?.length) {
      for (const w of d.warnings) {
        alerts.push(
          el("div", { class: "alert-bar alert-warn" }, [icon("warning"), el("span", { text: w })]),
        );
      }
    }
    if (alerts.length > 0) {
      sections.push(el("section", { class: "ins-section alerts-stack" }, alerts));
    }

    // 3. Affected / PR Impact section
    if (d.affected) {
      const br = blastRadius(model, changedMods, { types: true });
      const inspectBtn = el("button", {
        class: "btn",
        text: "Inspect affected in Graph",
      });
      inspectBtn.addEventListener("click", () =>
        nav.go({ view: "graph", color: "affected", onlyAffected: true }),
      );
      const body = el("div", { class: "ins-card" }, [
        el("div", { class: "ins-card-head" }, [
          el("h3", {
            text: `PR / Affected Impact${d.affected.gitRef ? ` (since ${d.affected.gitRef})` : ""}`,
          }),
          inspectBtn,
        ]),
        el("div", { class: "ins-meta-row" }, [
          el("span", { class: "chip", text: `${d.affected.changed} directly changed` }),
          el("span", { class: "chip", text: `${d.affected.affected} total affected` }),
          el("span", { class: "chip", text: `${br.direct} direct dependents` }),
          el("span", { class: "chip", text: `max depth ${br.maxDepth}` }),
          ...(br.affectedPackages.length
            ? [
                el("span", {
                  class: "chip",
                  text: `packages: ${br.affectedPackages.join(", ")}`,
                }),
              ]
            : []),
        ]),
        ...(br.topFolders.length
          ? [
              el(
                "div",
                { class: "ins-chips-row" },
                br.topFolders.map((tf) => {
                  const b = el("button", {
                    class: "btn small-btn",
                    text: `${model.dirPaths[tf.dir] || "(root)"} (${tf.count})`,
                  });
                  b.addEventListener("click", () => nav.focus(tf.dir, { color: "affected" }));
                  return b;
                }),
              ),
            ]
          : []),
      ]);
      sections.push(el("section", { class: "ins-section" }, [body]));
    }

    // 4. Workspace Packages Matrix
    const wpMat = workspacePackageMatrix(model, { types: true });
    if (wpMat) {
      const tableRows = wpMat.packages.map((p) => {
        const meta = instabilityMeta(p.instability);
        const statusCls = meta.cls === "high" ? "bad" : meta.cls === "mid" ? "warn" : "ok";
        const tr = el("tr", { class: "clickable" }, [
          el("td", { text: p.name }),
          el("td", { class: "muted", text: p.dir || "." }),
          el("td", { class: "num", text: String(p.modules) }),
          el("td", { class: "num", text: String(p.ca) }),
          el("td", { class: "num", text: String(p.ce) }),
          el("td", { class: "num" }, [
            el("span", { text: `${meta.pct}% ` }),
            el("span", { class: `badge ${statusCls}`, text: meta.label }),
          ]),
          el("td", {
            class: `num${p.errors ? " sev-error" : p.warnings ? " sev-warn" : ""}`,
            text: p.errors || p.warnings ? `${p.errors}E / ${p.warnings}W` : "0",
          }),
        ]);
        tr.addEventListener("click", () => nav.focus(p.dirId));
        return tr;
      });
      const card = el("div", { class: "ins-card" }, [
        el("div", { class: "ins-card-head" }, [
          el("h3", { text: `Workspace Packages (${wpMat.packages.length})` }),
          ...(wpMat.mutualCycles.length
            ? [
                el("span", {
                  class: "badge bad",
                  text: `${wpMat.mutualCycles.length} mutual package cycle${wpMat.mutualCycles.length === 1 ? "" : "s"}`,
                }),
              ]
            : []),
        ]),
        el("div", { class: "table-wrap" }, [
          el("table", { class: "ins-table" }, [
            el("thead", {}, [
              el("tr", {}, [
                el("th", { text: "Package" }),
                el("th", { text: "Dir" }),
                el("th", { class: "num", text: "Modules" }),
                el("th", { class: "num", text: "Incoming" }),
                el("th", { class: "num", text: "Outgoing" }),
                el("th", { class: "num", text: "Instability" }),
                el("th", { class: "num", text: "Violations" }),
              ]),
            ]),
            el("tbody", {}, tableRows),
          ]),
        ]),
      ]);
      sections.push(el("section", { class: "ins-section" }, [card]));
    }

    // 5. Architecture Layers Matrix
    const lMat = layerMatrix(model, { types: true });
    if (lMat) {
      const colorBtn = el("button", { class: "btn", text: "Color Graph by Layer" });
      colorBtn.addEventListener("click", () => nav.go({ view: "graph", color: "layer" }));
      const headerCells = [
        el("th", { text: "From \\ To" }),
        ...lMat.names.map((n, i) =>
          el("th", { class: "num" }, [
            el("span", {
              class: "layer-swatch",
              attrs: { style: `background:${layerColor(i)}` },
            }),
            n,
          ]),
        ),
      ];
      const bodyRows = lMat.names.map((name, r) =>
        el("tr", {}, [
          el("th", {}, [
            el("span", {
              class: "layer-swatch",
              attrs: { style: `background:${layerColor(r)}` },
            }),
            `${name} `,
            el("span", { class: "muted small", text: `(${lMat.moduleCounts[r]})` }),
          ]),
          ...lMat.cells[r].map((cell) => {
            const cls = [
              "num",
              "matrix-cell",
              cell.from === cell.to
                ? "cell-self"
                : cell.violations > 0
                  ? "cell-bad"
                  : !cell.allowed && cell.count > 0
                    ? "cell-bad"
                    : !cell.allowed
                      ? "cell-forbid"
                      : cell.count > 0
                        ? "cell-ok"
                        : "cell-empty",
            ].join(" ");
            return el("td", {
              class: cls,
              text: cell.count > 0 ? String(cell.count) : cell.allowed ? "·" : "×",
              title: `${lMat.names[cell.from]} → ${lMat.names[cell.to]}: ${cell.count} dep(s) (${cell.allowed ? "allowed" : "forbidden"}${cell.violations ? `, ${cell.violations} violation(s)` : ""})`,
            });
          }),
        ]),
      );
      const card = el("div", { class: "ins-card" }, [
        el("div", { class: "ins-card-head" }, [
          el("h3", { text: "Architecture Layers Matrix" }),
          colorBtn,
        ]),
        el("div", { class: "table-wrap" }, [
          el("table", { class: "ins-table matrix-table" }, [
            el("thead", {}, [el("tr", {}, headerCells)]),
            el("tbody", {}, bodyRows),
          ]),
        ]),
      ]);
      sections.push(el("section", { class: "ins-section" }, [card]));
    }

    // 6. Hotspots Explorer
    const hotspotHost = el("div", { class: "ins-card" });
    sections.push(el("section", { class: "ins-section" }, [hotspotHost]));

    this.root.replaceChildren(...sections);

    // Measure the tallest tab once in the live DOM so switching tabs never makes the scrollbar jump.
    const tabIds: HotspotTab[] = ["hubs", "fanout", "instability", "cycles", "entries", "orphans"];
    let tallest = 0;
    for (const id of tabIds) {
      const list = this.buildHotspotList(id, hotspots, cycles);
      hotspotHost.replaceChildren(list);
      const h = list.getBoundingClientRect().height;
      if (h > tallest) tallest = h;
    }
    this.hotspotMinHeight = Math.ceil(tallest);
    this.paintHotspots(hotspotHost, hotspots, cycles);
  }

  private buildHotspotList(
    tab: HotspotTab,
    hotspots: ReturnType<typeof couplingHotspots>,
    cycles: ReturnType<typeof allCycles>,
  ): HTMLElement {
    const { model, nav } = this;
    const listEl = el("div", { class: "hotspot-list" });
    if (this.hotspotMinHeight > 0) {
      listEl.style.minHeight = `${this.hotspotMinHeight}px`;
    }

    if (tab === "cycles") {
      if (cycles.length === 0) {
        listEl.append(el("p", { class: "muted", text: "No circular dependencies detected." }));
      } else {
        for (const scc of cycles.slice(0, 30)) {
          const row = el("div", { class: "hotspot-row clickable" }, [
            el("div", { class: "hotspot-main" }, [
              el("b", { text: `${scc.modules.length} modules` }),
              el("span", {
                class: "muted small",
                text: ` · ${scc.internalEdges} internal edges · ${scc.folders} folder${scc.folders === 1 ? "" : "s"}`,
              }),
              el("div", {
                class: "muted small",
                text: scc.modules
                  .slice(0, 5)
                  .map((m) => model.modPaths[m])
                  .join(" → "),
              }),
            ]),
            el("span", { class: "badge bad", text: "Cycle" }),
          ]);
          row.addEventListener("click", () => nav.focus(model.nodeOfMod(scc.modules[0])));
          listEl.append(row);
        }
      }
      return listEl;
    }

    const mods =
      tab === "hubs"
        ? hotspots.coreHubs
        : tab === "fanout"
          ? hotspots.highFanOut
          : tab === "instability"
            ? hotspots.instabilityRisk
            : tab === "entries"
              ? hotspots.entries
              : hotspots.orphans;

    if (mods.length === 0) {
      listEl.append(el("p", { class: "muted", text: "None found." }));
    } else {
      for (const m of mods.slice(0, 50)) {
        const met = model.moduleMetrics(m, true);
        const inst = instabilityMeta(met.instability);
        const statusCls = inst.cls === "high" ? "bad" : inst.cls === "mid" ? "warn" : "ok";
        const f = model.modFlags[m];
        const row = el("div", { class: "hotspot-row clickable" }, [
          el("div", { class: "hotspot-main" }, [
            el("span", { text: model.modPaths[m] }),
            ...(f & MOD_ENTRY ? [el("span", { class: "badge", text: "entry" })] : []),
            ...(f & MOD_DEV_ENTRY ? [el("span", { class: "badge", text: "dev-entry" })] : []),
          ]),
          el("div", { class: "hotspot-metrics muted small" }, [
            el("span", { text: `In ${met.ca}` }),
            el("span", { text: `Out ${met.ce}` }),
            el("span", { text: `${inst.pct}%` }),
            el("span", { class: `badge ${statusCls}`, text: inst.label }),
            ...(model.modErrors[m]
              ? [el("span", { class: "badge bad", text: `${model.modErrors[m]}E` })]
              : []),
          ]),
        ]);
        row.addEventListener("click", () => nav.focus(model.nodeOfMod(m)));
        listEl.append(row);
      }
    }
    return listEl;
  }

  private paintHotspots(
    host: HTMLElement,
    hotspots: ReturnType<typeof couplingHotspots>,
    cycles: ReturnType<typeof allCycles>,
  ): void {
    const tabs: [HotspotTab, string, number][] = [
      ["hubs", "Most Incoming", hotspots.coreHubs.length],
      ["fanout", "Most Outgoing", hotspots.highFanOut.length],
      ["instability", "Instability Risk", hotspots.instabilityRisk.length],
      ["cycles", "Circular Groups", cycles.length],
      ["entries", "Entry Points", hotspots.entries.length],
      ["orphans", "Orphans", hotspots.orphans.length],
    ];

    const seg = el(
      "div",
      { class: "seg ins-seg" },
      tabs.map(([id, label, count]) => {
        const b = el("button", { class: `seg-tab${this.hotspotTab === id ? " active" : ""}` }, [
          label,
          el("span", { class: "pill", text: String(count) }),
        ]);
        b.addEventListener("click", () => {
          this.hotspotTab = id;
          this.paintHotspots(host, hotspots, cycles);
        });
        return b;
      }),
    );

    const listEl = this.buildHotspotList(this.hotspotTab, hotspots, cycles);
    host.replaceChildren(el("h3", { text: "Hotspots Explorer" }), seg, listEl);
  }
}
