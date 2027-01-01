import { MapView } from "./mapview";
import { mapScope, resolveFolder } from "../graph/map";
import type { MapScope } from "../graph/map";
import type { Direction } from "../graph/logic";
import type { Model } from "../data/model";
import type { Nav } from "../state/nav";
import { NeighbourhoodView } from "./nbview";
import { layoutChain, layoutNeighbourhood } from "../graph/neighbourhood";
import type { Neighbourhood } from "../graph/neighbourhood";
import { scopeInfo } from "../state/scope";
import { FolderTree } from "./tree";
import type { LinkTarget } from "./panel";
import { filteredViolationIndices, openViolationInGraph } from "./violations";
import { el, formatNumber, icon } from "../ui/ui";
import type { Tooltip } from "../ui/ui";

/** What the panel lists for a pseudo-box or a folded row. */
export interface Members {
  title: string;
  nodes: number[];
}

/**
 * The dependency graph: a folder tree, the picture, and the toolbar that limits it.
 * A folder shows the map of its children; a module shows its neighbourhood or a horizontal chain.
 */
export class GraphPage {
  readonly root = el("div", { class: "graph-page" });
  private readonly crumbs = el("div", { class: "crumbs" });
  private readonly info = el("span", { class: "muted small" });
  private readonly hops = el(
    "select",
    { class: "toolbar-select", title: "Hops" },
    [1, 2, 3].map((n) =>
      el("option", { text: `${n} hop${n > 1 ? "s" : ""}`, attrs: { value: String(n) } }),
    ),
  );
  private readonly dir = el("select", { class: "toolbar-select", title: "Direction" }, [
    el("option", { text: "Imports and importers", attrs: { value: "both" } }),
    el("option", { text: "Imports only", attrs: { value: "imports" } }),
    el("option", { text: "Importers only", attrs: { value: "importers" } }),
  ]);
  private readonly nbSettingsGroup: HTMLElement;
  private readonly diffToggle: HTMLButtonElement | null;
  private readonly diffLegend: HTMLElement | null;
  private readonly packages = el("button", {
    class: "btn toggle",
    text: "Packages",
    title: "Show the packages and built-in modules a folder uses",
  });
  private readonly types = el("button", {
    class: "btn toggle",
    text: "Type-only",
    title: "Count the type-only dependencies",
  });
  private readonly settingsBtn = el(
    "button",
    { class: "btn toggle settings-btn", title: "View & display settings" },
    [icon("sliders"), " Settings"],
  );
  private readonly settingsPop = el("div", { class: "settings-pop" });
  private readonly pathBtn = el(
    "button",
    { class: "btn toggle", title: "Find shortest dependency path between two modules (P)" },
    [icon("path"), " Path"],
  );
  private readonly pathBar = el("div", { class: "path-bar" });
  private readonly pathFrom = el("input", {
    class: "toolbar-input path-input",
    attrs: { type: "text", placeholder: "From module path…", list: "ox-mod-list" },
  });
  private readonly pathTo = el("input", {
    class: "toolbar-input path-input",
    attrs: { type: "text", placeholder: "To module path…", list: "ox-mod-list" },
  });
  private readonly pathStatus = el("span", { class: "muted small" });
  private readonly triageBar = el("div", { class: "triage-bar" });
  private readonly hiddenChip = el("button", { class: "btn" });
  private readonly weakChip = el("button", { class: "btn" });
  private readonly treePane: HTMLElement;
  private readonly treeGrip: HTMLElement;
  private readonly tree: FolderTree;
  private readonly map: MapView;
  private readonly nbView: NeighbourhoodView;
  private active: "map" | "nb" = "map";
  private lastKey = "";
  private shownFocus: string | undefined | null = null;
  private shownChain = "";
  private showWeak = false;
  private pathBarOpen = false;
  private lastMap: MapScope | null = null;
  private lastNb: Neighbourhood | null = null;
  private current: number | undefined;
  private modListPopulated = false;
  private readonly modList = el("datalist", { attrs: { id: "ox-mod-list" } });
  private treeFilterTimer = 0;
  private lastTriageFilterKey = "";
  private lastTriageList: number[] = [];

  constructor(
    host: HTMLElement,
    private readonly model: Model,
    private readonly nav: Nav,
    tip: Tooltip,
  ) {
    this.diffToggle = model.hasDiff
      ? el("button", {
          class: "btn toggle diff-focus-btn",
          title: "Toggle between Blast Radius focus and Full graph",
        })
      : null;
    this.diffToggle?.addEventListener("click", () => {
      const cur = nav.state().diffFocus ?? true;
      nav.go({ diffFocus: cur ? false : undefined }, true);
    });
    this.diffLegend = model.hasDiff
      ? el("div", { class: "diff-legend" }, [
          el("span", { class: "legend-item diff-added", text: "+ Added" }),
          el("span", { class: "legend-item diff-removed", text: "− Removed" }),
          el("span", { class: "legend-item diff-modified", text: "~ Modified" }),
          el("span", { class: "legend-item diff-impacted", text: "⚡ Blast radius" }),
        ])
      : null;

    const change = () =>
      nav.go({ hops: Number(this.hops.value), dir: this.dir.value as Direction }, true);
    this.hops.addEventListener("change", change);
    this.dir.addEventListener("change", change);
    this.packages.addEventListener("click", () => nav.go({ pkgs: !nav.state().pkgs }, true));
    this.types.addEventListener("click", () => nav.go({ types: !nav.state().types }, true));
    this.hiddenChip.addEventListener("click", () => nav.go({ hide: undefined }, true));
    this.weakChip.addEventListener("click", () => {
      this.showWeak = !this.showWeak;
      this.show();
    });

    // Zoom inside Settings popover
    const zoomOut = el("button", { class: "btn icon-only", text: "−", title: "Zoom out" });
    zoomOut.addEventListener("click", () => this.zoomBy(0.8));
    const fit = el("button", { class: "btn", text: "Fit", title: "Fit picture to screen" });
    fit.addEventListener("click", () => this.fit());
    const zoomIn = el("button", { class: "btn icon-only", text: "+", title: "Zoom in" });
    zoomIn.addEventListener("click", () => this.zoomBy(1.25));

    this.nbSettingsGroup = el("div", { class: "settings-group" }, [
      el("div", { class: "settings-label", text: "Neighbourhood" }),
      el("div", { class: "settings-row" }, [this.hops, this.dir]),
    ]);

    this.settingsPop.append(
      this.nbSettingsGroup,
      el("div", { class: "settings-group" }, [
        el("div", { class: "settings-label", text: "Display" }),
        el("div", { class: "settings-row" }, [this.packages, this.types]),
      ]),
      el("div", { class: "settings-group" }, [
        el("div", { class: "settings-label", text: "Canvas" }),
        el("div", { class: "settings-row" }, [
          el("div", { class: "zoom-group" }, [zoomOut, fit, zoomIn]),
        ]),
      ]),
    );
    this.settingsPop.hidden = true;

    this.settingsBtn.addEventListener("click", (e) => {
      e.stopPropagation();
      const open = Boolean(this.settingsPop.hidden);
      this.settingsPop.hidden = !open;
      this.settingsBtn.classList.toggle("on", open);
    });
    this.settingsPop.addEventListener("click", (e) => e.stopPropagation());
    document.addEventListener("click", () => {
      if (!this.settingsPop.hidden) {
        this.settingsPop.hidden = true;
        this.settingsBtn.classList.remove("on");
      }
    });

    // Path finder bar (datalist populated lazily when first opened)
    const runPath = () => {
      const a = this.pathFrom.value.trim();
      const b = this.pathTo.value.trim();
      if (!a || !b) return;
      nav.go({ path: `${a}>${b}`, vidx: undefined });
    };
    const swapBtn = el("button", { class: "btn path-btn", text: "⇄", title: "Swap from and to" });
    swapBtn.addEventListener("click", () => {
      const tmp = this.pathFrom.value;
      this.pathFrom.value = this.pathTo.value;
      this.pathTo.value = tmp;
      if (this.pathFrom.value && this.pathTo.value) runPath();
    });
    const traceBtn = el("button", { class: "btn path-btn", text: "Trace" });
    traceBtn.addEventListener("click", runPath);
    const clearPathBtn = el("button", { class: "btn path-btn", text: "Clear" });
    clearPathBtn.addEventListener("click", () => {
      this.pathBarOpen = false;
      this.pathFrom.value = "";
      this.pathTo.value = "";
      nav.go({ path: undefined });
    });
    this.pathFrom.addEventListener("keydown", (e) => e.key === "Enter" && runPath());
    this.pathTo.addEventListener("keydown", (e) => e.key === "Enter" && runPath());
    this.pathBar.append(
      el("span", { class: "muted small path-label", text: "Path:" }),
      this.pathFrom,
      swapBtn,
      this.pathTo,
      traceBtn,
      clearPathBtn,
      this.pathStatus,
      this.modList,
    );
    this.pathBar.hidden = true;
    this.pathBtn.addEventListener("click", () => {
      this.pathBarOpen = !this.pathBarOpen;
      if (!this.pathBarOpen && nav.state().path) {
        nav.go({ path: undefined });
      } else {
        this.pathBar.hidden = !this.pathBarOpen;
        this.pathBtn.classList.toggle("on", this.pathBarOpen);
        if (this.pathBarOpen) {
          this.ensureModList();
          this.pathFrom.focus();
        }
      }
    });

    this.triageBar.hidden = true;

    const select = (node: number | null, box?: string) =>
      nav.go({ sel: node === null ? undefined : model.path(node), link: undefined, box }, true);
    const selectLink = (s: string, t: string) =>
      nav.go({ link: `${s}>${t}`, sel: undefined, box: undefined }, true);

    const canvasHost = el("div", { class: "graph-host" });
    this.tree = new FolderTree(model, {
      onFocus: (n) => nav.focus(n),
      onSelect: (n) => select(n),
      onHide: (n) => this.hide(n),
    });

    // Folder tree header & filter bar (styled like the right inspector)
    const treeFilter = el("input", {
      class: "tree-filter-input",
      attrs: { type: "search", placeholder: "Filter folders…", "aria-label": "Filter folder tree" },
    });
    treeFilter.addEventListener("input", () => {
      clearTimeout(this.treeFilterTimer);
      this.treeFilterTimer = window.setTimeout(() => {
        this.tree.setFilter(treeFilter.value);
      }, 120);
    });
    const collapse = el(
      "button",
      {
        class: "btn icon-only",
        title: "Collapse all folders",
        attrs: { "aria-label": "Collapse all folders" },
      },
      [icon("collapse")],
    );
    collapse.addEventListener("click", () => this.tree.collapseAll());
    this.treePane = el("div", { class: "tree-pane" }, [
      el("div", { class: "tree-top" }, [
        el("div", { class: "tree-head" }, [
          el("h2", { class: "head" }, [icon("folder"), "Folders"]),
          collapse,
        ]),
        treeFilter,
      ]),
      this.tree.root,
    ]);

    this.treeGrip = el("div", { class: "tree-grip", title: "Drag to resize" });
    this.treeGrip.addEventListener("pointerdown", (e) => {
      this.treeGrip.setPointerCapture(e.pointerId);
      const move = (m: PointerEvent) => {
        const left = this.treePane.getBoundingClientRect().left;
        this.treePane.style.width = `${Math.max(140, Math.min(600, m.clientX - left))}px`;
      };
      const up = () => {
        this.treeGrip.removeEventListener("pointermove", move);
        this.treeGrip.removeEventListener("pointerup", up);
      };
      this.treeGrip.addEventListener("pointermove", move);
      this.treeGrip.addEventListener("pointerup", up);
    });

    const settingsWrap = el("div", { class: "settings-wrap" }, [
      this.settingsBtn,
      this.settingsPop,
    ]);
    const toolbarItems: HTMLElement[] = [
      this.crumbs,
      this.info,
      ...(this.diffToggle ? [this.diffToggle] : []),
      this.pathBtn,
      this.weakChip,
      this.hiddenChip,
      settingsWrap,
    ];

    const graphMain = el("div", { class: "graph-main" }, [
      el("div", { class: "toolbar" }, toolbarItems),
      ...(this.diffLegend ? [this.diffLegend] : []),
      this.pathBar,
      this.triageBar,
      canvasHost,
    ]);

    this.root.append(this.treePane, this.treeGrip, graphMain);
    if (window.innerWidth <= 960) {
      this.treePane.classList.add("collapsed");
      this.treeGrip.hidden = true;
    }
    host.append(this.root);

    this.map = new MapView(
      canvasHost,
      model,
      {
        onSelect: select,
        onSelectLink: selectLink,
        onDrill: (n) => nav.focus(n),
        onFocus: (n) => nav.focus(n),
        onExpandUnchanged: () => nav.go({ diffFocus: false }, true),
      },
      tip,
    );
    this.nbView = new NeighbourhoodView(
      canvasHost,
      model,
      {
        onSelect: select,
        onSelectLink: selectLink,
        onRecentre: (n) => nav.focus(n),
        onOpenFolder: (d) => nav.focus(d),
      },
      tip,
    );
  }

  toggleTree(): boolean {
    const collapsed = this.treePane.classList.toggle("collapsed");
    this.treeGrip.hidden = collapsed;
    return collapsed;
  }

  show(): void {
    const { model, nav } = this;
    const s = nav.state();
    const info = scopeInfo(model, s);
    const hidden = new Set(s.hide ?? []);

    // Sync path finder bar with URL state
    if (s.path) {
      this.pathBarOpen = true;
      this.ensureModList();
      const [a, b] = s.path.split(">");
      if (document.activeElement !== this.pathFrom) this.pathFrom.value = a ?? "";
      if (document.activeElement !== this.pathTo) this.pathTo.value = b ?? "";
      if (a && b) {
        this.pathStatus.textContent =
          info.chain.length > 0
            ? `${formatNumber(info.chain.length - 1)} hop${info.chain.length - 1 === 1 ? "" : "s"}`
            : "No path found";
      } else {
        this.pathStatus.textContent = "Pick destination module";
      }
    } else {
      this.pathStatus.textContent = "";
    }
    this.pathBar.hidden = !this.pathBarOpen;
    this.pathBtn.classList.toggle("on", this.pathBarOpen || Boolean(s.path));

    // Sync Violation Triage Strip
    this.paintTriageBar(info.violationIndex);

    const chainMode = info.chain.length > 0;
    const moduleScope = chainMode || (info.focus !== undefined && !model.isDir(info.focus));
    this.active = moduleScope ? "nb" : "map";
    this.map.root.hidden = moduleScope;
    this.nbView.root.hidden = !moduleScope;

    const chainKey = info.chain.join(",");
    const refit = this.shownFocus !== s.focus || this.shownChain !== chainKey;
    if (refit) this.showWeak = false;
    this.shownFocus = s.focus;
    this.shownChain = chainKey;

    const sel = s.sel ? model.nodeByPath(s.sel) : -1;
    const selected = sel >= 0 ? sel : undefined;
    let selectedLink: { s: string; t: string } | undefined;
    if (s.link) {
      const idx = s.link.indexOf(">");
      if (idx > 0) selectedLink = { s: s.link.slice(0, idx), t: s.link.slice(idx + 1) };
    }
    const paint = { selected, selectedBox: s.box, selectedLink };
    const hide = (s.hide ?? []).join(",");

    if (chainMode) {
      const key = ["chain", chainKey, s.types].join("|");
      if (key !== this.lastKey || !this.lastNb) {
        this.lastNb = layoutChain(model, info.chain);
      }
      this.lastKey = key;
      this.nbView.show(this.lastNb, { ...paint, key, refit, chainMode: true });
      this.current = info.focus;
      this.info.textContent = `${formatNumber(info.chain.length)} modules · ${formatNumber(Math.max(0, info.chain.length - 1))} hops`;
      this.weakChip.hidden = true;
    } else if (moduleScope) {
      const m = model.modOf(info.focus!);
      const key = ["nb", m, s.hops, s.dir, s.types, s.pkgs, hide, info.cycle.join(",")].join("|");
      if (key !== this.lastKey || !this.lastNb) {
        this.lastNb = layoutNeighbourhood(model, m, {
          hops: s.hops,
          dir: s.dir,
          types: s.types,
          pkgs: s.pkgs,
          hidden,
          cycle: info.cycle,
        });
      }
      this.lastKey = key;
      this.nbView.show(this.lastNb, { ...paint, key, refit, chainMode: false });
      this.current = info.focus;
      const modules = this.lastNb.items.filter((i) => i.module !== undefined).length;
      this.info.textContent = `${formatNumber(modules)} modules · ${formatNumber(this.lastNb.edges.length)} lines`;
      this.weakChip.hidden = true;
    } else {
      const requested = info.focus ?? 0;
      const diffFocus = model.hasDiff && (s.diffFocus ?? true);
      const key = ["map", requested, s.types, s.pkgs, diffFocus, hide].join("|");
      if (key !== this.lastKey || !this.lastMap) {
        this.lastMap = mapScope(model, requested, {
          hidden,
          types: s.types,
          pkgs: s.pkgs,
          diffFocus,
        });
      }
      this.lastKey = key;
      this.map.show(this.lastMap, {
        ...paint,
        key: `${key}|${this.showWeak}`,
        refit,
        showWeak: this.showWeak,
        folderCycle: info.folderCycle,
      });
      this.current = this.lastMap.folder;
      this.info.textContent = `${formatNumber(this.lastMap.boxes.length)} boxes · ${formatNumber(this.lastMap.links.length)} links`;
      const weak = this.map.weakHidden;
      this.weakChip.hidden = weak === 0;
      this.weakChip.textContent = this.showWeak
        ? "Show only the strong links"
        : `${formatNumber(weak)} weak link${weak === 1 ? "" : "s"} hidden · show`;
    }

    this.tree.update({
      hidden,
      focus: this.current !== undefined && this.current > 0 ? this.current : undefined,
      selected,
    });

    // toolbar & settings popover visibility/values
    this.nbSettingsGroup.hidden = !moduleScope || chainMode;
    if (this.diffToggle) {
      const diffFocus = s.diffFocus ?? true;
      this.diffToggle.hidden = moduleScope;
      this.diffToggle.classList.toggle("on", diffFocus);
      this.diffToggle.textContent = diffFocus ? "⚡ Blast radius" : "Full graph";
    }
    if (this.diffLegend) {
      this.diffLegend.hidden = moduleScope;
    }
    this.hops.value = String(s.hops);
    this.dir.value = s.dir;
    this.packages.classList.toggle("on", s.pkgs);
    this.types.classList.toggle("on", s.types);
    this.hiddenChip.hidden = hidden.size === 0;
    this.hiddenChip.textContent = `${formatNumber(hidden.size)} hidden · show all`;
    this.paintCrumbs(this.current, info.cycle.length, info.chain.length, info.folderCycle.length);
  }

  fit(): void {
    (this.active === "nb" ? this.nbView : this.map).fit();
  }

  zoomBy(factor: number): void {
    (this.active === "nb" ? this.nbView : this.map).zoomBy(factor);
  }

  members(id: string): Members | undefined {
    return (this.active === "nb" ? this.nbView : this.map).members(id);
  }

  /** Resolve a `link` hash (`s>t`) into a `LinkTarget` (supporting pseudo-boxes). */
  linkTarget(rawLink: string): LinkTarget | undefined {
    const idx = rawLink.indexOf(">");
    if (idx <= 0) return undefined;
    const sk = rawLink.slice(0, idx);
    const tk = rawLink.slice(idx + 1);
    const a = this.map.boxEndpoint(sk) ?? this.nodeEndpoint(sk);
    const b = this.map.boxEndpoint(tk) ?? this.nodeEndpoint(tk);
    if (!a || !b) return undefined;
    return {
      labelS: a.label,
      labelT: b.label,
      pathS: a.node >= 0 ? this.model.path(a.node) : a.label,
      pathT: b.node >= 0 ? this.model.path(b.node) : b.label,
      nodeS: a.node,
      nodeT: b.node,
      membersS: a.members,
      membersT: b.members,
    };
  }

  private nodeEndpoint(
    key: string,
  ): { label: string; node: number; members: number[] } | undefined {
    const node = this.model.nodeByPath(key);
    if (node < 0) return undefined;
    return { label: this.model.name(node), node, members: [node] };
  }

  onKey(e: KeyboardEvent): boolean {
    if (e.ctrlKey || e.metaKey || e.altKey) return false;
    const { model, nav } = this;
    const s = nav.state();
    const sel = s.sel ? model.nodeByPath(s.sel) : -1;
    switch (e.key) {
      case "Escape":
      case "Backspace":
      case "ArrowLeft":
        if (e.key === "Escape" && !this.settingsPop.hidden) {
          this.settingsPop.hidden = true;
          this.settingsBtn.classList.remove("on");
          return true;
        }
        if (e.key === "Escape" && (this.pathBarOpen || s.path)) {
          this.pathBarOpen = false;
          nav.go({ path: undefined });
          return true;
        }
        return this.up();
      case "f":
      case "F":
      case "Enter":
        if (sel > 0) nav.focus(sel);
        return sel > 0;
      case "h":
      case "H":
        if (sel > 0) this.hide(sel);
        return sel > 0;
      case "p":
      case "P":
        this.pathBarOpen = !this.pathBarOpen;
        if (!this.pathBarOpen && s.path) {
          nav.go({ path: undefined });
        } else {
          this.pathBar.hidden = !this.pathBarOpen;
          this.pathBtn.classList.toggle("on", this.pathBarOpen);
          if (this.pathBarOpen) {
            this.ensureModList();
            this.pathFrom.focus();
          }
        }
        return true;
      case "[":
        return this.stepViolation(-1);
      case "]":
        return this.stepViolation(1);
    }
    return false;
  }

  private ensureModList(): void {
    if (this.modListPopulated) return;
    this.modListPopulated = true;
    const frag = document.createDocumentFragment();
    const limit = Math.min(this.model.nMods, 2000);
    for (let m = 0; m < limit; m++) {
      frag.append(el("option", { attrs: { value: this.model.modPaths[m] } }));
    }
    this.modList.append(frag);
  }

  private triageList(): number[] {
    const s = this.nav.state();
    const key = [
      s.sev ?? "",
      s.rule ?? "",
      s.kind ?? "",
      s.fixable ? "1" : "",
      s.pkg ?? "",
      s.q ?? "",
    ].join("|");
    if (key !== this.lastTriageFilterKey) {
      this.lastTriageFilterKey = key;
      this.lastTriageList = filteredViolationIndices(this.model, s);
    }
    return this.lastTriageList;
  }

  private stepViolation(delta: -1 | 1): boolean {
    const s = this.nav.state();
    if (s.vidx === undefined) return false;
    const list = this.triageList();
    if (list.length === 0) return false;
    const cur = list.indexOf(s.vidx);
    const nextIdx = list[(cur + delta + list.length) % list.length];
    openViolationInGraph(this.model, this.nav, nextIdx);
    return true;
  }

  private paintTriageBar(vidx: number | undefined): void {
    if (vidx === undefined) {
      this.triageBar.hidden = true;
      return;
    }
    const v = this.model.data.violations[vidx];
    if (!v) {
      this.triageBar.hidden = true;
      return;
    }
    const list = this.triageList();
    const pos = list.indexOf(vidx);
    const prev = el("button", {
      class: "btn small-btn",
      text: "‹ Prev",
      title: "Previous violation ([)",
    });
    prev.addEventListener("click", () => this.stepViolation(-1));
    const next = el("button", {
      class: "btn small-btn",
      text: "Next ›",
      title: "Next violation (])",
    });
    next.addEventListener("click", () => this.stepViolation(1));
    const close = el("button", {
      class: "btn small-btn",
      text: "×",
      title: "Exit violation triage",
    });
    close.addEventListener("click", () => this.nav.go({ vidx: undefined }));
    this.triageBar.hidden = false;
    this.triageBar.replaceChildren(
      el("span", { class: `dot sev-${v.level}` }),
      el("b", { class: `sev-${v.level}`, text: this.model.data.rules[v.rule] }),
      el("span", { class: "triage-msg", text: v.message }),
      el("span", {
        class: "muted small",
        text: pos >= 0 ? `${formatNumber(pos + 1)} / ${formatNumber(list.length)}` : "",
      }),
      prev,
      next,
      close,
    );
  }

  private up(): boolean {
    const { model, nav } = this;
    const hidden = new Set(nav.state().hide ?? []);
    const node = this.current;
    if (node === undefined || node === 0) return false;
    let p = model.parent(node);
    if (model.isDir(node)) {
      while (p > 0 && resolveFolder(model, p, hidden) === node) p = model.parent(p);
      if (p === 0 && resolveFolder(model, 0, hidden) === node) return false;
    }
    nav.focus(p > 0 ? p : null);
    return true;
  }

  private hide(n: number): void {
    const hide = new Set(this.nav.state().hide ?? []);
    if (!hide.delete(n)) hide.add(n);
    this.nav.go({ hide: hide.size ? [...hide] : undefined, sel: undefined, box: undefined }, true);
  }

  private paintCrumbs(
    focus: number | undefined,
    cycle: number,
    chain: number,
    folderCycle: number,
  ): void {
    const { model, nav } = this;
    const chainNodes =
      focus === undefined || focus === 0
        ? []
        : [...model.ancestors(focus).reverse().slice(1), focus];
    const crumb = (label: string, node: number | null, current: boolean) => {
      const b = el("button", { class: "crumb", text: label, title: "Show this level" });
      b.disabled = current;
      b.addEventListener("click", () => nav.focus(node));
      return b;
    };
    const parts: (Node | string)[] = [crumb("project", null, focus === undefined || focus === 0)];
    for (const n of chainNodes) {
      parts.push(
        el("span", { class: "crumb-sep", text: "›" }),
        crumb(model.name(n), n, n === focus),
      );
    }
    if (cycle)
      parts.push(el("span", { class: "muted small", text: ` · cycle of ${formatNumber(cycle)}` }));
    else if (chain)
      parts.push(
        el("span", { class: "muted small", text: ` · path (${formatNumber(chain - 1)} hops)` }),
      );
    else if (folderCycle)
      parts.push(
        el("span", {
          class: "muted small",
          text: ` · folder cycle of ${formatNumber(folderCycle)}`,
        }),
      );
    this.crumbs.replaceChildren(...parts);
  }
}
