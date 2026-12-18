import type { Model } from "../data/model";
import {
  DIFF_ADDED,
  DIFF_IMPACTED,
  DIFF_MODIFIED,
  DIFF_REMOVED,
  EDGE_DIFF_ADDED,
  EDGE_DIFF_REMOVED,
} from "../data/types";
import type { Neighbourhood, NbEdge } from "../graph/neighbourhood";
import { arrowFor, ENTER_CLASS, pinHover, setHover, svgEl, svgText, Viewport } from "../ui/svgview";
import { formatNumber, instabilityMeta, layerColor } from "../ui/ui";
import type { Tooltip } from "../ui/ui";

export interface NbCallbacks {
  /** A click on a module row (a node), a folded row (its id), or the background (`null`). */
  onSelect(node: number | null, box?: string): void;
  onSelectLink(s: string, t: string): void;
  /** A double click on a module: put it in the middle. */
  onRecentre(node: number): void;
  /** A double click on a folder header: the map of that folder. */
  onOpenFolder(dir: number): void;
}

export interface NbPaint {
  selected?: number;
  selectedBox?: string;
  selectedLink?: { s: string; t: string };
}

export interface NbShow extends NbPaint {
  key: string;
  refit: boolean;
  /** True when rendering a horizontal non-cyclic chain (reachability or shortest path). */
  chainMode?: boolean;
}

const TOP = 30;

/** A module in the middle, its importers in columns to the left and its imports to the right. */
export class NeighbourhoodView {
  readonly root = document.createElement("div");
  private readonly viewport: Viewport;
  private nb: Neighbourhood | null = null;
  private lastKey: string | null = null;
  private itemEls: SVGGElement[] = [];
  private scene: SVGGElement | null = null;
  private touch = new Map<number, Element[]>();
  private edgeEls: SVGGElement[] = [];

  constructor(
    host: HTMLElement,
    private readonly model: Model,
    private readonly cb: NbCallbacks,
    private readonly tip: Tooltip,
  ) {
    this.root.className = "map-host";
    host.append(this.root);
    this.viewport = new Viewport(this.root);
    this.viewport.svg.setAttribute("aria-label", "Neighbourhood of a module");
    this.viewport.svg.addEventListener("click", (e) => {
      if (e.target === this.viewport.svg) cb.onSelect(null);
    });
  }

  fit(): void {
    this.viewport.fit();
  }

  zoomBy(factor: number): void {
    this.viewport.zoomBy(factor);
  }

  /** The nodes behind a folded row, for the side panel. */
  members(id: string): { title: string; nodes: number[] } | undefined {
    const item = this.nb?.items.find((i) => i.id === id);
    return item?.members ? { title: item.label, nodes: item.members } : undefined;
  }

  show(nb: Neighbourhood, o: NbShow): void {
    if (o.key === this.lastKey && this.nb) {
      this.nb = nb;
      this.paint(o);
      return;
    }
    this.lastKey = o.key;
    this.nb = nb;
    this.build(nb, o);
    this.paint(o);
  }

  private build(nb: Neighbourhood, o: NbShow): void {
    const { model } = this;
    const scene = svgEl("g", { class: o.refit ? `scene ${ENTER_CLASS}` : "scene" });
    // column titles
    for (const c of nb.columns) {
      const title = o.chainMode
        ? c.col === 0
          ? "Start"
          : c.col === nb.columns.length - 1
            ? "Target"
            : `Hop ${formatNumber(c.col)}`
        : c.col === 0
          ? nb.items.some((i) => i.col === 0 && i.module !== nb.focus)
            ? "Cycle"
            : "Module"
          : `${c.col < 0 ? "Importers" : "Imports"} · ${formatNumber(Math.abs(c.col))} hop${Math.abs(c.col) === 1 ? "" : "s"}`;
      scene.append(svgText(title, c.x + c.w / 2, 12, "lane-title", { "text-anchor": "middle" }));
    }
    const body = svgEl("g", { transform: `translate(0,${TOP})` });
    scene.append(body);

    const touch = new Map<number, Element[]>();
    const touching = (item: number, ...els: Element[]) => {
      const list = touch.get(item);
      if (list) list.push(...els);
      else touch.set(item, [...els]);
    };

    this.itemEls = nb.items.map((it) => {
      const dCls =
        it.diffStatus === DIFF_ADDED
          ? "diff-added"
          : it.diffStatus === DIFF_REMOVED
            ? "diff-removed"
            : it.diffStatus === DIFF_MODIFIED
              ? "diff-modified"
              : it.diffStatus === DIFF_IMPACTED
                ? "diff-impacted"
                : "";
      const cls = [
        "nb-item",
        `kind-${it.kind}`,
        it.focus ? "focus" : "",
        it.cyclic ? "cyclic" : "",
        dCls,
      ]
        .filter(Boolean)
        .join(" ");
      const g = svgEl("g", { class: cls, transform: `translate(${it.x},${it.y})` });
      if (it.kind === "header") {
        g.append(svgText(it.label, 2, 13, "nb-header"));
        if (it.dir !== undefined) {
          g.setAttribute("tabindex", "0");
          g.setAttribute("role", "button");
          g.addEventListener("dblclick", (e) => {
            e.stopPropagation();
            this.cb.onOpenFolder(it.dir!);
          });
          g.addEventListener("pointerenter", (e) =>
            this.tip.show(e.clientX, e.clientY, [
              it.label,
              "Double-click for the map of this folder",
            ]),
          );
          g.addEventListener("pointermove", (e) => this.tip.move(e.clientX, e.clientY));
          g.addEventListener("pointerleave", () => this.tip.hide());
        }
        return g;
      }
      g.setAttribute("tabindex", "0");
      g.setAttribute("role", "button");
      g.append(svgEl("rect", { class: "nb-rect", width: it.w, height: it.h, rx: 6 }));
      if (it.layer !== undefined && it.layer >= 0) {
        g.append(
          svgEl("rect", {
            x: 1,
            y: 1,
            width: 3,
            height: it.h - 2,
            rx: 1.5,
            fill: layerColor(it.layer),
          }),
        );
      }
      g.append(svgText(it.label, 10, it.h / 2 + 4, "nb-label"));
      if (it.errors && it.errors > 0) {
        g.append(svgEl("circle", { cx: it.w - 9, cy: it.h / 2, r: 3.5, class: "nb-dot-error" }));
      } else if (it.warnings && it.warnings > 0) {
        g.append(svgEl("circle", { cx: it.w - 9, cy: it.h / 2, r: 3.5, class: "nb-dot-warn" }));
      } else if (it.diffStatus === DIFF_ADDED) {
        g.append(svgEl("circle", { cx: it.w - 9, cy: it.h / 2, r: 3.5, class: "nb-dot-ok" }));
      } else if (it.diffStatus === DIFF_REMOVED) {
        g.append(svgEl("circle", { cx: it.w - 9, cy: it.h / 2, r: 3.5, class: "nb-dot-error" }));
      } else if (it.diffStatus === DIFF_MODIFIED || it.diffStatus === DIFF_IMPACTED) {
        g.append(svgEl("circle", { cx: it.w - 9, cy: it.h / 2, r: 3.5, class: "nb-dot-warn" }));
      }
      g.addEventListener("click", (e) => {
        e.stopPropagation();
        if (it.module !== undefined) this.cb.onSelect(model.nodeOfMod(it.module));
        else this.cb.onSelect(null, it.id);
      });
      if (it.module !== undefined) {
        g.addEventListener("dblclick", (e) => {
          e.stopPropagation();
          this.cb.onRecentre(model.nodeOfMod(it.module!));
        });
        g.addEventListener("keydown", (e) => {
          if (e.key !== "Enter") return;
          e.preventDefault();
          e.stopPropagation();
          this.cb.onRecentre(model.nodeOfMod(it.module!));
        });
        g.addEventListener("pointerenter", (e) => {
          const m = it.module!;
          const met = model.moduleMetrics(m, true);
          const im = instabilityMeta(met.instability);
          const layerName =
            it.layer !== undefined && it.layer >= 0
              ? model.data.layers?.names[it.layer]
              : undefined;
          const lines = [
            model.modPaths[m],
            o.chainMode
              ? `step ${formatNumber(it.col)}`
              : it.cyclic
                ? "in a cycle with the module in the middle"
                : `${formatNumber(Math.abs(it.col))} hop${Math.abs(it.col) === 1 ? "" : "s"} away`,
            `Incoming ${formatNumber(met.ca)} · Outgoing ${formatNumber(met.ce)} · Instability ${formatNumber(im.pct)}% (${im.label})${layerName ? ` · layer ${layerName}` : ""}`,
          ];
          if (model.modErrors[m] || model.modWarnings[m]) {
            lines.push(
              `${formatNumber(model.modErrors[m])} error${model.modErrors[m] === 1 ? "" : "s"}, ${formatNumber(model.modWarnings[m])} warning${model.modWarnings[m] === 1 ? "" : "s"}`,
            );
          }
          lines.push("Double-click to put it in the middle");
          this.tip.show(e.clientX, e.clientY, lines);
        });
        g.addEventListener("pointermove", (e) => this.tip.move(e.clientX, e.clientY));
      } else {
        g.addEventListener("pointerenter", (e) =>
          this.tip.show(e.clientX, e.clientY, [it.label, "Click to list them"]),
        );
        g.addEventListener("pointermove", (e) => this.tip.move(e.clientX, e.clientY));
      }
      g.addEventListener("pointerleave", () => {
        this.tip.hide();
      });
      return g;
    });

    const edgeLayer = svgEl("g", { class: "links" });
    this.edgeEls = nb.edges.map((e: NbEdge) => {
      const bad = e.circular || e.error || e.back;
      const cut = Boolean(e.recommendedCut);
      const edgeDiff: "added" | "removed" | "blast" | undefined =
        e.diffStatus === EDGE_DIFF_ADDED
          ? "added"
          : e.diffStatus === EDGE_DIFF_REMOVED
            ? "removed"
            : e.blast
              ? "blast"
              : undefined;
      const cls = [
        "link",
        cut ? "cut" : edgeDiff ? `diff-${edgeDiff}` : bad ? "bad" : e.warn ? "warn" : "",
        e.typeOnly ? "type-only" : "",
      ]
        .filter(Boolean)
        .join(" ");
      const children: SVGElement[] = [
        svgEl("path", { class: "hit", d: e.d }),
        svgEl("path", {
          class: "line",
          d: e.d,
          "stroke-width": cut ? 2.4 : 1.5,
          "marker-end": arrowFor(
            bad && !cut && !edgeDiff,
            e.warn && !bad && !cut && !edgeDiff,
            cut,
            cut ? undefined : edgeDiff,
          ),
        }),
      ];
      if (e.label) {
        const aIt = nb.items[e.from];
        const bIt = nb.items[e.to];
        const mx = (aIt.x + aIt.w + bIt.x) / 2;
        const my = (aIt.y + aIt.h / 2 + bIt.y + bIt.h / 2) / 2 - 8;
        children.push(svgText(e.label, mx, my, "edge-pill", { "text-anchor": "middle" }));
      }
      const g = svgEl("g", { class: cls }, children);
      const a = this.itemEls[e.from];
      const b = this.itemEls[e.to];
      touching(e.from, g, b);
      touching(e.to, g, a);
      g.addEventListener("pointerenter", (ev) => {
        setHover(scene, [g, a, b]);
        const m1 = nb.items[e.from].module!;
        const m2 = nb.items[e.to].module!;
        const line = model.edgeLine[e.edge];
        this.tip.show(ev.clientX, ev.clientY, [
          `${model.data.modules.name[m1]} → ${model.data.modules.name[m2]}${line ? ` (line ${line})` : ""}`,
          ...(e.typeOnly ? ["type-only import"] : []),
          ...(e.back ? ["closes a cycle"] : []),
          ...(cut ? ["Recommended edge to break this cycle"] : []),
          "Click to see the import",
        ]);
      });
      g.addEventListener("pointerleave", () => {
        setHover(scene, null);
        this.tip.hide();
      });
      g.addEventListener("pointermove", (ev) => this.tip.move(ev.clientX, ev.clientY));
      g.addEventListener("click", (ev) => {
        ev.stopPropagation();
        this.cb.onSelectLink(
          model.modPaths[nb.items[e.from].module!],
          model.modPaths[nb.items[e.to].module!],
        );
      });
      edgeLayer.append(g);
      return g;
    });

    nb.items.forEach((it, i) => {
      if (it.kind !== "module") return;
      this.itemEls[i].addEventListener("pointerenter", () =>
        setHover(scene, [this.itemEls[i], ...(touch.get(i) ?? [])]),
      );
      this.itemEls[i].addEventListener("pointerleave", () => setHover(scene, null));
    });

    body.append(edgeLayer);
    const itemLayer = svgEl("g", { class: "boxes" });
    itemLayer.append(...this.itemEls);
    body.append(itemLayer);
    this.scene = scene;
    this.touch = touch;
    this.viewport.set(scene, nb.width, nb.height + TOP, o.refit);
  }

  private paint(o: NbPaint): void {
    const nb = this.nb;
    if (!nb) return;
    let pinned = -1;
    nb.items.forEach((it, i) => {
      const on =
        it.module !== undefined
          ? this.model.nodeOfMod(it.module) === o.selected
          : it.kind !== "header" && it.id === o.selectedBox;
      this.itemEls[i]?.classList.toggle("selected", on);
      // the middle module is selected by default, and lighting all its lines would dim the rest of every picture
      if (on && it.module !== nb.focus) pinned = i;
    });
    // a selected module keeps its lines lit, like a hover does
    if (this.scene) {
      pinHover(
        this.scene,
        pinned >= 0 ? [this.itemEls[pinned], ...(this.touch.get(pinned) ?? [])] : null,
      );
    }
    const sl = o.selectedLink;
    nb.edges.forEach((e, k) => {
      const on =
        sl !== undefined &&
        this.model.modPaths[nb.items[e.from].module!] === sl.s &&
        this.model.modPaths[nb.items[e.to].module!] === sl.t;
      this.edgeEls[k]?.classList.toggle("selected", on);
    });
  }
}
