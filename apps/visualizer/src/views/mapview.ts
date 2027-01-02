import { arcPath, clip, curvePath, layoutLayers, textWidth } from "../graph/layout";
import type { Point } from "../graph/layout";
import type { Link } from "../graph/logic";
import { weakThreshold } from "../graph/map";
import type { MapBox, MapPort, MapScope, PackageChip } from "../graph/map";
import type { Model } from "../data/model";
import {
  DIFF_ADDED,
  DIFF_IMPACTED,
  DIFF_MODIFIED,
  DIFF_REMOVED,
  DIFF_UNCHANGED,
} from "../data/types";
import { arrowFor, ENTER_CLASS, pinHover, setHover, svgEl, svgText, Viewport } from "../ui/svgview";
import { formatNumber } from "../ui/ui";
import type { Tooltip } from "../ui/ui";

export interface MapCallbacks {
  /** A click on a box (a node, or a pseudo-box id), a package, or the background (`null`). */
  onSelect(node: number | null, box?: string): void;
  /** A click on a line between two boxes (supports pseudo-boxes via `box:files` / `box:folders`). */
  onSelectLink(s: string, t: string): void;
  /** A double click or Enter on a box: show the folder, or the neighbourhood of the module. */
  onDrill(node: number): void;
  /** A click on a port: show that folder. */
  onFocus(node: number): void;
  /** A click on an `N unchanged` pill: expand to Full graph. */
  onExpandUnchanged?: () => void;
}

export interface MapPaint {
  selected?: number;
  /** A pseudo-box or folded port that is selected. */
  selectedBox?: string;
  selectedLink?: { s: string; t: string };
  /** Highlighted folder ids from a folder-cycle violation. */
  folderCycle?: readonly number[];
}

export interface MapShow extends MapPaint {
  /** Everything that changes the layout: when it stays the same, only selection & overlays repaint. */
  key: string;
  /** Fit the picture to the screen (a new scope), instead of keeping the view. */
  refit: boolean;
  /** Draw the weak links too. */
  showWeak: boolean;
}

const BOX_H = 44;
const DIFF_BOX_H = 60;
const FOOTER_H = 18;
const FRAME_PAD = 28;
const PILL_H = 24;
const CHIP_H = 22;

const boxWidth = (b: MapBox, diffMode: boolean) => {
  const base = textWidth(b.label) + 44;
  if (b.kind === "unchanged") return Math.min(240, Math.max(150, textWidth(`${b.label} · ⤢`) + 28));
  if (diffMode && b.pkgChange && (b.pkgChange.fromVersion || b.pkgChange.toVersion)) {
    const ver = `${b.pkgChange.fromVersion ?? ""} → ${b.pkgChange.toVersion ?? ""}`;
    return Math.min(260, Math.max(130, base, textWidth(ver) + 28));
  }
  return Math.min(250, Math.max(120, base));
};

/** The id a selection uses for a pseudo-box. */
const pseudoId = (b: MapBox): string | undefined =>
  b.kind === "files" || b.kind === "folders" || b.kind === "unchanged" ? b.kind : undefined;

function diffClass(status: number): string {
  switch (status) {
    case DIFF_ADDED:
      return "diff-added";
    case DIFF_REMOVED:
      return "diff-removed";
    case DIFF_MODIFIED:
      return "diff-modified";
    case DIFF_IMPACTED:
      return "diff-impacted";
    default:
      return "";
  }
}

function footerPath(w: number, h: number, fh: number, r = 7): string {
  const y0 = h - fh;
  return `M0,${y0} H${w} V${h - r} Q${w},${h} ${w - r},${h} H${r} Q0,${h} 0,${h - r} Z`;
}

function diffFooterText(b: MapBox): string {
  if (b.pkgChange) {
    const c = b.pkgChange.change;
    if (c === "major") return "↑ Major upgrade";
    if (c === "minor") return "↑ Minor upgrade";
    if (c === "patch") return "↑ Patch upgrade";
    if (c === "added") return "+ Package added";
    if (c === "removed") return "− Package removed";
  }
  if (b.diffStatus === DIFF_ADDED) {
    return b.kind === "dir" && b.added > 1 ? `+ Added · ${formatNumber(b.added)} files` : "+ Added";
  }
  if (b.diffStatus === DIFF_REMOVED) {
    return b.kind === "dir" && b.removed > 1
      ? `− Removed · ${formatNumber(b.removed)} files`
      : "− Removed";
  }
  if (b.diffStatus === DIFF_MODIFIED) {
    const parts: string[] = [];
    if (b.added > 0) parts.push(`+${formatNumber(b.added)}`);
    if (b.removed > 0) parts.push(`−${formatNumber(b.removed)}`);
    if (b.modified > 0) parts.push(`~${formatNumber(b.modified)}`);
    return parts.length > 0 && b.kind === "dir" ? `~ Modified · ${parts.join(" ")}` : "~ Modified";
  }
  if (b.diffStatus === DIFF_IMPACTED) {
    if (b.kind === "dir") {
      return `⚡ Blast radius · ${formatNumber(b.impacted)} impacted`;
    }
    const h = Math.max(1, b.minBlastDepth);
    return `⚡ Transitive · ${formatNumber(h)} hop${h === 1 ? "" : "s"}`;
  }
  return "";
}

/** Boxes for the children of one folder, and the lines between them: the architecture map. */
export class MapView {
  readonly root = document.createElement("div");
  private readonly viewport: Viewport;
  private scope: MapScope | null = null;
  private lastKey: string | null = null;
  private scene: SVGGElement | null = null;
  private boxEls: SVGGElement[] = [];
  private boxOut = new Int32Array(0);
  private boxIn = new Int32Array(0);
  /** The lines and boxes that touch each box. */
  private touch = new Map<number, Element[]>();
  private linkEls: { el: SVGGElement; s: number; t: number }[] = [];
  private portEls: { el: SVGGElement; id: string }[] = [];
  /** How many weak links the picture leaves out unless they are asked for. */
  weakHidden = 0;

  constructor(
    host: HTMLElement,
    private readonly model: Model,
    private readonly cb: MapCallbacks,
    private readonly tip: Tooltip,
  ) {
    this.root.className = model.hasDiff ? "map-host diff-mode" : "map-host";
    host.append(this.root);
    this.viewport = new Viewport(this.root);
    this.viewport.svg.addEventListener("click", (e) => {
      const t = e.target as Element;
      if (t === this.viewport.svg || t.classList.contains("scope-frame")) cb.onSelect(null);
    });
    this.viewport.svg.setAttribute("aria-label", "Architecture map");
  }

  get folder(): number | undefined {
    return this.scope?.folder;
  }

  fit(): void {
    this.viewport.fit();
  }

  zoomBy(factor: number): void {
    this.viewport.zoomBy(factor);
  }

  /** The nodes behind a pseudo-box, folded port, or overflow packages chip, for the side panel. */
  members(id: string): { title: string; nodes: number[] } | undefined {
    const s = this.scope;
    if (!s) return undefined;
    if (id === "more-packages" && s.morePackages.length > 0) {
      return {
        title: `More packages (${formatNumber(s.morePackages.length)})`,
        nodes: s.morePackages.map((p) => this.model.nodeOfMod(p.module)),
      };
    }
    if (id === "unchanged-packages" && s.unchangedPackages.length > 0) {
      return {
        title: `Unchanged packages (${formatNumber(s.unchangedPackages.length)})`,
        nodes: s.unchangedPackages.map((p) => this.model.nodeOfMod(p.module)),
      };
    }
    const box = s.boxes.find((b) => pseudoId(b) === id);
    if (box) return { title: box.label, nodes: box.members };
    const side = id === "ports-out" ? s.portsOut : id === "ports-in" ? s.portsIn : undefined;
    const port = side?.find((p) => p.node < 0);
    if (port?.nodes) {
      return { title: id === "ports-out" ? "Also depends on" : "Also used by", nodes: port.nodes };
    }
    return undefined;
  }

  /** Resolve a link endpoint string (`path` or `box:files`/`box:folders`) to member node ids and label. */
  boxEndpoint(key: string): { label: string; node: number; members: number[] } | undefined {
    const s = this.scope;
    if (!s) return undefined;
    if (key.startsWith("box:")) {
      const id = key.slice(4);
      const box = s.boxes.find((b) => pseudoId(b) === id);
      if (box) return { label: box.label, node: -1, members: box.members };
    }
    const node = this.model.nodeByPath(key);
    if (node >= 0) return { label: this.model.name(node), node, members: [node] };
    return undefined;
  }

  show(scope: MapScope, o: MapShow): void {
    if (o.key === this.lastKey && this.scene) {
      this.paint(o);
      return;
    }
    this.lastKey = o.key;
    this.scope = scope;
    this.build(scope, o);
    this.paint(o);
  }

  private build(scope: MapScope, o: MapShow): void {
    const diffMode = this.model.hasDiff;
    const rowH = diffMode ? DIFF_BOX_H : BOX_H;
    const links = this.visibleLinks(scope, o.showWeak);
    this.weakHidden = scope.links.length - this.visibleLinks(scope, false).length;
    const lay = layoutLayers(
      scope.boxes.map((b) => ({ name: b.label, width: boxWidth(b, diffMode) })),
      links.map((l) => [l.s, l.t] as [number, number]),
      { rowHeight: rowH, reverse: true },
    );

    // ports are pills on the top and bottom of the frame; the packages lane is below it
    const pillW = (p: MapPort) =>
      Math.min(260, textWidth(`${p.label} · ${formatNumber(p.count)}`) + 24);
    const rowW = (ports: MapPort[]) =>
      ports.reduce((s, p) => s + pillW(p), 0) + Math.max(0, ports.length - 1) * 12;
    const width = Math.max(
      lay.width + 2 * FRAME_PAD,
      rowW(scope.portsIn) + 24,
      rowW(scope.portsOut) + 24,
      scope.packages.length > 0 ? 420 : 0,
      scope.boxes.length === 0 ? 260 : 0,
    );
    const frameTop = scope.portsOut.length > 0 ? PILL_H / 2 + 6 : 0;
    const frameH = Math.max(lay.height, scope.boxes.length === 0 ? 40 : 0) + 2 * FRAME_PAD;
    const frameBottom = frameTop + frameH;
    const ox = (width - lay.width) / 2;
    const oy = frameTop + FRAME_PAD;
    const shift = (p: Point): Point => ({ x: p.x + ox, y: p.y + oy });

    const scene = svgEl("g", { class: o.refit ? `scene ${ENTER_CLASS}` : "scene" });
    scene.append(
      svgEl("rect", {
        class: "scope-frame",
        x: 0,
        y: frameTop,
        width,
        height: frameH,
        rx: 14,
      }),
    );
    if (scope.boxes.length === 0) {
      scene.append(
        svgText("Nothing to draw here", width / 2, frameTop + frameH / 2 + 4, "empty", {
          "text-anchor": "middle",
        }),
      );
    }

    // cycles
    for (const f of lay.frames) {
      const label = `cycle of ${formatNumber(f.nodes.length)}`;
      scene.append(
        svgEl("rect", {
          class: "cycle-frame",
          x: f.box.x + ox,
          y: f.box.y + oy,
          width: f.box.w,
          height: f.box.h,
          rx: 10,
        }),
        svgText(label, f.box.x + ox + 10, f.box.y + oy + 12, "cycle-label"),
      );
    }

    const touch = new Map<number, Element[]>();
    const touching = (box: number, ...els: Element[]) => {
      const list = touch.get(box);
      if (list) list.push(...els);
      else touch.set(box, [...els]);
    };

    const boxOut = new Int32Array(scope.boxes.length);
    const boxIn = new Int32Array(scope.boxes.length);
    for (const l of scope.links) {
      boxOut[l.s] += l.count;
      boxIn[l.t] += l.count;
    }
    this.boxOut = boxOut;
    this.boxIn = boxIn;

    // boxes (made first so that links can name them, added last so that they sit on top)
    this.boxEls = scope.boxes.map((b, i) => {
      const r = lay.boxes[i];
      const dCls = diffClass(b.diffStatus);
      const isPill = b.kind === "unchanged";
      const pillY = isPill ? (r.h - 32) / 2 : 0;
      const g = svgEl("g", {
        class: ["box", `kind-${b.kind}`, dCls].filter(Boolean).join(" "),
        transform: `translate(${r.x + ox},${r.y + oy + pillY})`,
        tabindex: 0,
        role: "button",
        "aria-label": b.label,
      });
      if (isPill) {
        const ph = 32;
        g.append(
          svgEl("rect", { class: "box-rect unchanged-pill", width: r.w, height: ph, rx: ph / 2 }),
          svgText(clip(`${b.label} · ⤢`, r.w - 20), r.w / 2, 20, "box-sub unchanged-pill-text", {
            "text-anchor": "middle",
          }),
        );
        this.listenBox(g, b, i);
        return g;
      }
      g.append(svgEl("rect", { class: "box-rect", width: r.w, height: r.h, rx: 7 }));
      const badge = b.errors > 0 ? b.errors : b.violations;
      const badgeText = badge > 0 ? formatNumber(badge) : "";
      const badgeW = textWidth(badgeText);
      const subParts: string[] = [];
      if (b.pkgChange && (b.pkgChange.fromVersion || b.pkgChange.toVersion)) {
        subParts.push(
          `${b.pkgChange.fromVersion ?? "new"} → ${b.pkgChange.toVersion ?? "removed"}`,
        );
      } else {
        subParts.push(
          b.kind === "mod"
            ? "module"
            : `${formatNumber(b.modules)} module${b.modules === 1 ? "" : "s"}`,
        );
        if (b.workspacePkg) subParts.push(b.workspacePkg);
        else if (b.isEntry) subParts.push("entry");
      }
      g.append(
        svgText(clip(b.label, r.w - 20 - badgeW - 4), 10, 18, "box-name"),
        svgText(clip(subParts.join(" · "), r.w - 20), 10, 33, "box-sub"),
      );
      if (badge > 0) {
        g.append(
          svgText(badgeText, r.w - 10, 18, `badge ${b.errors > 0 ? "sev-error" : "sev-warn"}`, {
            "text-anchor": "end",
          }),
        );
      }
      if (diffMode && b.diffStatus !== DIFF_UNCHANGED) {
        const footerTxt = diffFooterText(b);
        if (footerTxt) {
          g.append(
            svgEl("path", {
              class: `diff-footer ${dCls}`,
              d: footerPath(r.w, r.h, FOOTER_H, 7),
            }),
            svgText(clip(footerTxt, r.w - 18), 10, r.h - 5, `diff-footer-text ${dCls}`),
          );
        }
      }
      this.listenBox(g, b, i);
      return g;
    });

    // lines
    const linkLayer = svgEl("g", { class: "links" });
    const endpointKey = (boxIdx: number): string | null => {
      const b = scope.boxes[boxIdx];
      if (b.node >= 0) return this.model.path(b.node);
      const pid = pseudoId(b);
      return pid ? `box:${pid}` : null;
    };
    this.linkEls = links.map((l, k) => {
      const route = lay.routes[k];
      const pts = route.points.map(shift);
      const d = route.inCycle && pts.length >= 2 ? arcPath(pts[0], pts[1]) : curvePath(pts);
      const bad = l.circular || l.error;
      const linkDiff: "added" | "removed" | "blast" | undefined = diffMode
        ? l.removed === l.count && l.removed > 0
          ? "removed"
          : l.added > 0
            ? "added"
            : l.blast
              ? "blast"
              : undefined
        : undefined;
      const cls = [
        "link",
        linkDiff ? `diff-${linkDiff}` : diffMode ? "diff-quiet" : "",
        !linkDiff && bad ? "bad" : !linkDiff && l.warn ? "warn" : "",
        l.typeOnly === l.count ? "type-only" : "",
      ]
        .filter(Boolean)
        .join(" ");
      const strokeWidth = Math.min(8, 1 + Math.log2(l.count));
      const g = svgEl("g", { class: cls }, [
        svgEl("path", { class: "hit", d }),
        svgEl("path", {
          class: "line",
          d,
          "stroke-width": strokeWidth,
          "marker-end": arrowFor(bad && !linkDiff, l.warn && !bad && !linkDiff, false, linkDiff),
        }),
      ]);
      touching(l.s, g, this.boxEls[l.t]);
      touching(l.t, g, this.boxEls[l.s]);
      g.addEventListener("pointerenter", (e) => {
        setHover(scene, [g, this.boxEls[l.s], this.boxEls[l.t]]);
        this.tip.show(e.clientX, e.clientY, this.linkTip(scope, l));
      });
      g.addEventListener("pointermove", (e) => this.tip.move(e.clientX, e.clientY));
      g.addEventListener("pointerleave", () => {
        setHover(scene, null);
        this.tip.hide();
      });
      g.addEventListener("click", (e) => {
        e.stopPropagation();
        const sk = endpointKey(l.s);
        const tk = endpointKey(l.t);
        if (sk && tk) this.cb.onSelectLink(sk, tk);
      });
      linkLayer.append(g);
      return { el: g, s: l.s, t: l.t };
    });
    scene.append(linkLayer);

    // ports
    const portLayer = svgEl("g", { class: "ports" });
    this.portEls = [];
    const placePorts = (ports: MapPort[], y: number, side: "in" | "out") => {
      let x = (width - rowW(ports)) / 2;
      for (const p of ports) {
        const w = pillW(p);
        const id = `ports-${side}`;
        const g = svgEl("g", {
          class: `port${p.node < 0 ? " folded" : ""}`,
          transform: `translate(${x},${y - PILL_H / 2})`,
          tabindex: 0,
          role: "button",
        });
        const countSuffix = ` · ${formatNumber(p.count)}`;
        g.append(
          svgEl("rect", { class: "port-rect", width: w, height: PILL_H, rx: PILL_H / 2 }),
          svgText(
            `${clip(p.label, Math.max(40, w - textWidth(countSuffix) - 16))}${countSuffix}`,
            w / 2,
            16,
            "port-text",
            { "text-anchor": "middle" },
          ),
        );
        const cx = x + w / 2;
        const lines = p.boxes.map((pb) => {
          const r = lay.boxes[pb.box];
          const bx = r.x + ox + r.w / 2;
          // what is imported is on top: the pills of "out" are above the frame, those of "in" below it
          const from: Point = side === "in" ? { x: cx, y: y - PILL_H / 2 } : { x: bx, y: r.y + oy };
          const to: Point =
            side === "in" ? { x: bx, y: r.y + oy + r.h } : { x: cx, y: y + PILL_H / 2 };
          const line = svgEl("path", {
            class: "port-line",
            d: curvePath([from, to]),
            "stroke-width": Math.min(5, 1 + Math.log2(pb.count) * 0.7),
            "marker-end": arrowFor(false, false),
          });
          touching(pb.box, line, g);
          return line;
        });
        for (const line of lines) portLayer.append(line);
        const litBoxes = p.boxes.map((pb) => this.boxEls[pb.box]);
        g.addEventListener("pointerenter", (e) => {
          setHover(scene, [g, ...lines, ...litBoxes]);
          this.tip.show(e.clientX, e.clientY, [
            p.node >= 0 ? this.model.path(p.node) : `${formatNumber(p.nodes?.length ?? 0)} more`,
            `${formatNumber(p.count)} import${p.count === 1 ? "" : "s"} ${side === "in" ? "into" : "out of"} this folder`,
            ...(p.node >= 0 ? ["Click to show it"] : []),
          ]);
        });
        g.addEventListener("pointermove", (e) => this.tip.move(e.clientX, e.clientY));
        g.addEventListener("pointerleave", () => {
          setHover(scene, null);
          this.tip.hide();
        });
        g.addEventListener("click", (e) => {
          e.stopPropagation();
          if (p.node >= 0) this.cb.onFocus(p.node);
          else this.cb.onSelect(null, id);
        });
        this.portEls.push({ el: g, id: p.node < 0 ? id : "" });
        portLayer.append(g);
        x += w + 12;
      }
    };
    placePorts(scope.portsOut, frameTop, "out");
    placePorts(scope.portsIn, frameBottom, "in");
    scene.append(portLayer);

    const boxLayer = svgEl("g", { class: "boxes" });
    boxLayer.append(...this.boxEls);
    scene.append(boxLayer);

    // packages
    let bottom = frameBottom + (scope.portsIn.length > 0 ? PILL_H / 2 : 0);
    if (scope.packages.length > 0 || scope.unchangedPackages.length > 0) {
      const y0 = bottom + 22;
      const extra = scope.morePackages.length;
      scene.append(
        svgText(
          `Packages · ${formatNumber(scope.packageTotal)} used, ${formatNumber(scope.packageImports)} imports`,
          0,
          y0,
          "lane-title",
        ),
      );
      let x = 0;
      let y = y0 + 10;
      const place = (
        label: string,
        count: number | null,
        module: number,
        files: string[] = [],
        boxId?: string,
        chip?: PackageChip,
      ) => {
        const verSuffix =
          chip?.pkgChange && (chip.pkgChange.fromVersion || chip.pkgChange.toVersion)
            ? ` ${chip.pkgChange.fromVersion ?? ""}→${chip.pkgChange.toVersion ?? ""}`
            : "";
        const text = count !== null ? `${label}${verSuffix} · ${formatNumber(count)}` : label;
        const w = Math.min(260, textWidth(text) + 20);
        if (x > 0 && x + w > width) {
          x = 0;
          y += CHIP_H + 6;
        }
        const dCls = chip ? diffClass(chip.diffStatus) : "";
        const g = svgEl(
          "g",
          {
            class: ["pkg-chip", dCls, boxId === "unchanged-packages" ? "pkg-unchanged" : ""]
              .filter(Boolean)
              .join(" "),
            transform: `translate(${x},${y})`,
            tabindex: 0,
            role: "button",
          },
          [
            svgEl("rect", { class: "pkg-rect", width: w, height: CHIP_H, rx: 6 }),
            svgText(clip(text, w - 14), 8, 15, "pkg-text"),
          ],
        );
        g.addEventListener("click", (e) => {
          e.stopPropagation();
          if (boxId === "unchanged-packages" && !e.shiftKey && this.cb.onExpandUnchanged) {
            this.cb.onExpandUnchanged();
          } else if (module >= 0) {
            this.cb.onSelect(this.model.nodeOfMod(module));
          } else if (boxId) {
            this.cb.onSelect(null, boxId);
          }
        });
        g.addEventListener("pointerenter", (e) =>
          this.tip.show(
            e.clientX,
            e.clientY,
            count !== null
              ? [
                  `${label}${verSuffix}`,
                  `${formatNumber(count)} import${count === 1 ? "" : "s"}`,
                  ...files.slice(0, 5),
                  ...(files.length > 5 ? [`+${formatNumber(files.length - 5)} more files`] : []),
                ]
              : boxId === "unchanged-packages"
                ? [label, "Click to expand full graph · Shift-click to list in inspector"]
                : [label, "Click to list remaining packages in the side panel"],
          ),
        );
        g.addEventListener("pointermove", (e) => this.tip.move(e.clientX, e.clientY));
        g.addEventListener("pointerleave", () => this.tip.hide());
        scene.append(g);
        x += w + 6;
      };
      for (const p of scope.packages) place(p.name, p.count, p.module, p.files, undefined, p);
      if (extra > 0) place(`+${formatNumber(extra)} more`, null, -1, [], "more-packages");
      if (scope.unchangedPackages.length > 0) {
        place(
          `${formatNumber(scope.unchangedPackages.length)} unchanged packages ⤢`,
          null,
          -1,
          [],
          "unchanged-packages",
        );
      }
      bottom = y + CHIP_H;
    }

    // hover: a box lights its lines and what they touch, and the rest fades
    scope.boxes.forEach((_, i) => {
      this.boxEls[i].addEventListener("pointerenter", () =>
        setHover(scene, [this.boxEls[i], ...(touch.get(i) ?? [])]),
      );
      this.boxEls[i].addEventListener("pointerleave", () => setHover(scene, null));
    });

    this.scene = scene;
    this.touch = touch;
    this.viewport.set(scene, width, bottom, o.refit);
  }

  private listenBox(g: SVGGElement, b: MapBox, i: number): void {
    const id = pseudoId(b);
    g.addEventListener("click", (e) => {
      e.stopPropagation();
      // the second click of a double click would land on the new picture and open a box there
      if (e.detail > 1) return;
      if (b.kind === "unchanged" && !e.shiftKey && this.cb.onExpandUnchanged) {
        this.cb.onExpandUnchanged();
        return;
      }
      // a click opens a folder or a module; Shift-click only selects it, and a pseudo-box can only be selected
      if (b.node >= 0 && !e.shiftKey) this.cb.onDrill(b.node);
      else this.cb.onSelect(b.node >= 0 ? b.node : null, id);
    });
    g.addEventListener("keydown", (e) => {
      if (e.key === "Enter" && b.node >= 0) {
        e.preventDefault();
        e.stopPropagation();
        this.cb.onDrill(b.node);
      }
    });
    g.addEventListener("pointerenter", (e) =>
      this.tip.show(e.clientX, e.clientY, this.boxTip(b, i)),
    );
    g.addEventListener("pointermove", (e) => this.tip.move(e.clientX, e.clientY));
    g.addEventListener("pointerleave", () => this.tip.hide());
  }

  private boxTip(b: MapBox, i: number): string[] {
    const out = this.boxOut[i] ?? 0;
    const into = this.boxIn[i] ?? 0;
    const lines = [
      b.node >= 0 ? this.model.path(b.node) || b.label : b.label,
      `${formatNumber(b.modules)} module${b.modules === 1 ? "" : "s"}`,
      `imports ${formatNumber(out)} · imported by ${formatNumber(into)} (inside this folder)`,
    ];
    if (b.errors || b.violations) {
      lines.push(
        `${formatNumber(b.errors)} error${b.errors === 1 ? "" : "s"}, ${formatNumber(b.violations - b.errors)} warning${b.violations - b.errors === 1 ? "" : "s"}`,
      );
    }
    lines.push(
      b.node >= 0 ? "Click to open · Shift-click for details" : "Click to list what is in it",
    );
    return lines;
  }

  private linkTip(scope: MapScope, l: Link): string[] {
    const lines = [
      `${scope.boxes[l.s].label} → ${scope.boxes[l.t].label}`,
      `${formatNumber(l.count)} import${l.count === 1 ? "" : "s"}${l.typeOnly ? ` (${formatNumber(l.typeOnly)} type-only)` : ""}`,
    ];
    if (l.circular) lines.push("part of a cycle");
    if (l.error) lines.push("has errors");
    else if (l.warn) lines.push("has warnings");
    return lines;
  }

  /** The links that get drawn: all of them in a small scope, else the strongest and those with violations. */
  private visibleLinks(scope: MapScope, showWeak: boolean): Link[] {
    if (showWeak) return scope.links;
    const th = weakThreshold(scope.links);
    return scope.links.filter(
      (l) =>
        l.count >= th || l.circular || l.error || l.warn || l.added > 0 || l.removed > 0 || l.blast,
    );
  }

  /** Selection and folder-cycle highlights: DOM attributes/classes only, no re-layout. */
  private paint(o: MapPaint): void {
    const s = this.scope;
    if (!s) return;
    const folderCycleSet = new Set(o.folderCycle ?? []);
    const boxInFolderCycle = (b: MapBox): boolean => {
      if (folderCycleSet.size === 0 || b.node < 0 || !this.model.isDir(b.node)) return false;
      for (const d of folderCycleSet) {
        if (b.node === d || this.model.isUnder(d, b.node)) return true;
      }
      return false;
    };
    let pinned = -1;
    s.boxes.forEach((b, i) => {
      const el = this.boxEls[i];
      if (!el) return;
      const on = b.node >= 0 ? b.node === o.selected : pseudoId(b) === o.selectedBox;
      el.classList.toggle("selected", on);
      el.classList.toggle("folder-cycle", boxInFolderCycle(b));
      if (on) pinned = i;
    });
    // a selected box keeps its lines lit, like a hover does
    if (this.scene) {
      pinHover(
        this.scene,
        pinned >= 0 ? [this.boxEls[pinned], ...(this.touch.get(pinned) ?? [])] : null,
      );
    }
    for (const p of this.portEls)
      p.el.classList.toggle("selected", p.id !== "" && p.id === o.selectedBox);
    const sl = o.selectedLink;
    const keyOf = (boxIdx: number): string | null => {
      const b = s.boxes[boxIdx];
      if (b.node >= 0) return this.model.path(b.node);
      const pid = pseudoId(b);
      return pid ? `box:${pid}` : null;
    };
    for (const l of this.linkEls) {
      const on = sl !== undefined && keyOf(l.s) === sl.s && keyOf(l.t) === sl.t;
      l.el.classList.toggle("selected", on);
    }
  }
}
