import type { Model } from "../data/model";
import {
  allCycles,
  couplingHotspots,
  layerMatrix,
  workspacePackageMatrix,
} from "../graph/analysis";
import type { Nav } from "../state/nav";
import { DIFF_REMOVED, MOD_DEV_ENTRY, MOD_ENTRY } from "../data/types";
import { copyText, el, formatNumber, icon, instabilityMeta, layerColor } from "../ui/ui";

type HotspotTab = "hubs" | "fanout" | "instability" | "cycles" | "entries" | "orphans";

/** Architecture health overview: KPIs, alerts, PR impact, monorepo matrix, layers matrix, and hotspots. */
export class InsightsView {
  readonly root = el("div", { class: "insights" });
  private hotspotTab: HotspotTab = "hubs";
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
    for (let m = 0; m < model.nMods; m++) {
      const st = model.modDiff(m);
      if (st === DIFF_REMOVED) continue;
      if (model.modKind[m] === 0) {
        localCount++;
        const f = model.modFlags[m];
        if (f & MOD_ENTRY) prodEntries++;
        if (f & MOD_DEV_ENTRY) devEntries++;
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
      kpi(
        "Modules",
        formatNumber(s.totalModules),
        `${formatNumber(localCount)} local · ${formatNumber(extCount)} external`,
        "",
        () => nav.go({ view: "graph" }),
      ),
      kpi(
        "Dependencies",
        formatNumber(s.totalDependencies),
        `${formatNumber(d.packages.length)} packages`,
        "",
        () => nav.go({ view: "graph" }),
      ),
      kpi(
        "Errors",
        formatNumber(s.error),
        s.error === 0 ? "Clean" : "Click to triage",
        s.error > 0 ? "kpi-error" : "kpi-ok",
        () => nav.go({ view: "violations", sev: "error" }),
      ),
      kpi(
        "Warnings",
        formatNumber(s.warn),
        s.warn === 0 ? "None" : "Click to review",
        s.warn > 0 ? "kpi-warn" : "",
        () => nav.go({ view: "violations", sev: "warn" }),
      ),
      kpi(
        "Circular groups",
        formatNumber(cycles.length),
        cycles.length === 0
          ? "Acyclic"
          : `Largest: ${formatNumber(cycles[0].modules.length)} modules`,
        cycles.length > 0 ? "kpi-warn" : "kpi-ok",
        () => {
          this.hotspotTab = "cycles";
          this.paintHotspots(hotspotHost, hotspots, cycles);
          hotspotHost.scrollIntoView({ behavior: "smooth", block: "nearest" });
        },
      ),
      kpi(
        "Orphans",
        formatNumber(hotspots.orphans.length),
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
        formatNumber(prodEntries + devEntries),
        `${formatNumber(prodEntries)} prod · ${formatNumber(devEntries)} dev`,
        "",
        () => {
          this.hotspotTab = "entries";
          this.paintHotspots(hotspotHost, hotspots, cycles);
          hotspotHost.scrollIntoView({ behavior: "smooth", block: "nearest" });
        },
      ),
      kpi(
        "Suppressed / Baselined",
        `${formatNumber(s.suppressed)} / ${formatNumber(s.baselined)}`,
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
            text: `${formatNumber(fixableCount)} violation${fixableCount === 1 ? "" : "s"} can be auto-fixed.`,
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
            text: `${formatNumber(d.staleBaseline.length)} stale baseline entr${d.staleBaseline.length === 1 ? "y" : "ies"} no longer match any violation.`,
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

    // 3. Git Diff & Blast Radius section
    if (d.diff) {
      const df = d.diff;
      const folderCounts = new Map<number, number>();
      for (const m of df.impactedModIds ?? []) {
        const dir = model.modDir[m];
        folderCounts.set(dir, (folderCounts.get(dir) ?? 0) + 1);
      }
      const topFolders = [...folderCounts]
        .map(([dir, count]) => ({ dir, count }))
        .sort((a, b) => b.count - a.count || a.dir - b.dir)
        .slice(0, 8);
      const inspectBtn = el("button", {
        class: "btn",
        text: "Inspect blast radius in Graph",
      });
      inspectBtn.addEventListener("click", () => nav.go({ view: "graph", diffFocus: undefined }));
      const diffCardChildren: HTMLElement[] = [
        el("div", { class: "ins-card-head" }, [
          el("h3", {
            text: `Git Diff & Blast Radius (${df.baseRef} ${df.baseSha} → ${df.headLabel})`,
          }),
          inspectBtn,
        ]),
        el("div", { class: "ins-meta-row" }, [
          el("span", {
            class: "chip chip-diff-added",
            text: `+${formatNumber(df.addedModules)} added`,
          }),
          el("span", {
            class: "chip chip-diff-removed",
            text: `−${formatNumber(df.removedModules)} removed`,
          }),
          el("span", {
            class: "chip chip-diff-modified",
            text: `~${formatNumber(df.modifiedModules)} modified`,
          }),
          el("span", {
            class: "chip chip-affected",
            text: `⚡ ${formatNumber(df.impactedModules)} impacted (depth ${formatNumber(df.maxBlastDepth)})`,
          }),
          el("span", {
            class: "chip",
            text: `edges +${formatNumber(df.addedEdges)} / −${formatNumber(df.removedEdges)}`,
          }),
          el("span", {
            class: "chip",
            text: `violations +${formatNumber(df.addedViolations)} / −${formatNumber(df.resolvedViolations)}`,
          }),
        ]),
      ];
      if (topFolders.length > 0) {
        diffCardChildren.push(
          el(
            "div",
            { class: "ins-chips-row" },
            topFolders.map((tf) => {
              const b = el("button", {
                class: "btn small-btn",
                text: `${model.dirPaths[tf.dir] || "(root)"} (${formatNumber(tf.count)})`,
              });
              b.addEventListener("click", () => nav.focus(tf.dir));
              return b;
            }),
          ),
        );
      }
      if (df.packageChanges?.length) {
        const rows = df.packageChanges.map((pc) =>
          el("tr", {}, [
            el("td", { text: pc.name }),
            el("td", { class: "muted small", text: pc.kind }),
            el("td", {}, [
              el("span", {
                class: `badge ${pc.change === "added" ? "ok" : pc.change === "removed" ? "bad" : "warn"}`,
                text: pc.change,
              }),
            ]),
            el("td", {
              class: "mono small",
              text: `${pc.fromVersion ?? "—"} → ${pc.toVersion ?? "—"}`,
            }),
            el("td", {
              class: "muted small",
              text:
                pc.requiredBy
                  ?.map((r) => `${r.workspace} (${r.section})`)
                  .slice(0, 3)
                  .join(", ") ?? "",
            }),
          ]),
        );
        diffCardChildren.push(
          el("div", { class: "pkg-changes-wrap" }, [
            el("h4", { class: "small muted", text: "Package & Version Changes" }),
            el("table", { class: "pkg-changes-table" }, [
              el("thead", {}, [
                el("tr", {}, [
                  el("th", { text: "Package" }),
                  el("th", { text: "Kind" }),
                  el("th", { text: "Change" }),
                  el("th", { text: "Version" }),
                  el("th", { text: "Required by" }),
                ]),
              ]),
              el("tbody", {}, rows),
            ]),
          ]),
        );
      }
      sections.push(
        el("section", { class: "ins-section" }, [
          el("div", { class: "ins-card" }, diffCardChildren),
        ]),
      );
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
          el("td", { class: "num", text: formatNumber(p.modules) }),
          el("td", { class: "num", text: formatNumber(p.ca) }),
          el("td", { class: "num", text: formatNumber(p.ce) }),
          el("td", { class: "num" }, [
            el("span", { text: `${formatNumber(meta.pct)}% ` }),
            el("span", { class: `badge ${statusCls}`, text: meta.label }),
          ]),
          el("td", {
            class: `num${p.errors ? " sev-error" : p.warnings ? " sev-warn" : ""}`,
            text:
              p.errors || p.warnings
                ? `${formatNumber(p.errors)}E / ${formatNumber(p.warnings)}W`
                : "0",
          }),
        ]);
        tr.addEventListener("click", () => nav.focus(p.dirId));
        return tr;
      });
      const card = el("div", { class: "ins-card" }, [
        el("div", { class: "ins-card-head" }, [
          el("h3", { text: `Workspace Packages (${formatNumber(wpMat.packages.length)})` }),
          ...(wpMat.mutualCycles.length
            ? [
                el("span", {
                  class: "badge bad",
                  text: `${formatNumber(wpMat.mutualCycles.length)} mutual package cycle${wpMat.mutualCycles.length === 1 ? "" : "s"}`,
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
            el("span", {
              class: "muted small",
              text: `(${formatNumber(lMat.moduleCounts[r])})`,
            }),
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
              text: cell.count > 0 ? formatNumber(cell.count) : cell.allowed ? "·" : "×",
              title: `${lMat.names[cell.from]} → ${lMat.names[cell.to]}: ${formatNumber(cell.count)} dep(s) (${cell.allowed ? "allowed" : "forbidden"}${cell.violations ? `, ${formatNumber(cell.violations)} violation(s)` : ""})`,
            });
          }),
        ]),
      );
      const card = el("div", { class: "ins-card" }, [
        el("div", { class: "ins-card-head" }, [el("h3", { text: "Architecture Layers Matrix" })]),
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
    this.paintHotspots(hotspotHost, hotspots, cycles);
  }

  private buildHotspotList(
    tab: HotspotTab,
    hotspots: ReturnType<typeof couplingHotspots>,
    cycles: ReturnType<typeof allCycles>,
  ): HTMLElement {
    const { model, nav } = this;
    const listEl = el("div", { class: "hotspot-list" });

    if (tab === "cycles") {
      if (cycles.length === 0) {
        listEl.append(el("p", { class: "muted", text: "No circular dependencies detected." }));
      } else {
        for (const scc of cycles.slice(0, 30)) {
          const row = el("div", { class: "hotspot-row clickable" }, [
            el("div", { class: "hotspot-main" }, [
              el("b", { text: `${formatNumber(scc.modules.length)} modules` }),
              el("span", {
                class: "muted small",
                text: ` · ${formatNumber(scc.internalEdges)} internal edges · ${formatNumber(scc.folders)} folder${scc.folders === 1 ? "" : "s"}`,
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
            el("span", { text: `In ${formatNumber(met.ca)}` }),
            el("span", { text: `Out ${formatNumber(met.ce)}` }),
            el("span", { text: `${formatNumber(inst.pct)}%` }),
            el("span", { class: `badge ${statusCls}`, text: inst.label }),
            ...(model.modErrors[m]
              ? [el("span", { class: "badge bad", text: `${formatNumber(model.modErrors[m])}E` })]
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
          el("span", { class: "pill", text: formatNumber(count) }),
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
