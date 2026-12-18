import type { Model } from "../data/model";
import { VIOL_DIFF_ADDED, VIOL_DIFF_RESOLVED } from "../data/types";
import type { Nav } from "../state/nav";
import type { GroupBy, ViewState, ViolDiffFilter } from "../state/state";
import { copyText, el, formatNumber, icon, ignoreDirective } from "../ui/ui";

/** Return violation indices matching the active filters in `s`. */
export function filteredViolationIndices(model: Model, s: ViewState): number[] {
  const data = model.data;
  const q = (s.q ?? "").trim().toLowerCase();
  const words = q ? q.split(/\s+/).filter(Boolean) : [];
  const out: number[] = [];
  data.violations.forEach((v, i) => {
    if (s.vdiff === "added" && model.violDiff(i) !== VIOL_DIFF_ADDED) return;
    if (s.vdiff === "resolved" && model.violDiff(i) !== VIOL_DIFF_RESOLVED) return;
    if (s.sev && v.level !== s.sev) return;
    if (s.rule && data.rules[v.rule] !== s.rule) return;
    if (s.kind && v.kind !== s.kind) return;
    if (s.fixable && !v.fixable) return;
    if (s.pkg) {
      const node =
        v.from !== undefined
          ? model.nodeOfMod(v.from)
          : v.file
            ? model.nearestDirOfPath(v.file)
            : -1;
      const wp = node >= 0 ? model.workspacePkgOfNode(node) : undefined;
      if (wp !== s.pkg) return;
    }
    if (words.length > 0) {
      const fromPath = v.from !== undefined ? model.modPaths[v.from] : (v.file ?? "");
      const toPath = v.to !== undefined ? model.modPaths[v.to] : (v.toName ?? "");
      const hay = `${data.rules[v.rule]} ${v.message} ${fromPath} ${toPath}`.toLowerCase();
      if (!words.every((w) => hay.includes(w))) return;
    }
    out.push(i);
  });
  return out;
}

/** Navigate to the best Graph view for violation `i`, setting `vidx` for Prev/Next triage. */
export function openViolationInGraph(model: Model, nav: Nav, i: number): void {
  const v = model.data.violations[i];
  if (!v) return;
  if (v.kind === "cycle" && v.dirs?.length) {
    // Folder cycle: focus the common parent directory so all cyclic folders appear on the Map
    const commonParent = model.parent(v.dirs[0]);
    nav.focus(commonParent > 0 ? commonParent : null, { vidx: i });
    return;
  }
  if (v.kind === "reachability" && v.path?.length) {
    nav.focus(model.nodeOfMod(v.path[0]), { vidx: i });
    return;
  }
  if (v.from !== undefined) {
    nav.focus(model.nodeOfMod(v.from), { vidx: i });
    return;
  }
  if (v.file) {
    const dir = model.nearestDirOfPath(v.file);
    nav.focus(dir > 0 ? dir : null, { vidx: i });
  }
}

const MAX_RENDERED_ITEMS = 500;

/** Triageable violations list with search, filters, grouping, and quick copy/editor actions. */
export class ViolationsView {
  readonly root = el("div", { class: "violations" });
  private searchTimer = 0;
  private readonly search: HTMLInputElement;
  private readonly sev: HTMLSelectElement;
  private readonly rule: HTMLSelectElement;
  private readonly kindSel: HTMLSelectElement;
  private readonly pkgSel: HTMLSelectElement | null;
  private readonly vdiffSel: HTMLSelectElement | null;
  private readonly groupSel: HTMLSelectElement;
  private readonly fixBtn: HTMLButtonElement | null;
  private readonly expandAll: HTMLButtonElement;
  private readonly countEl: HTMLSpanElement;
  private readonly body = el("div", { class: "groups" });

  constructor(
    host: HTMLElement,
    private readonly model: Model,
    private readonly nav: Nav,
  ) {
    const data = model.data;
    this.search = el("input", {
      class: "toolbar-input",
      attrs: {
        type: "search",
        placeholder: "Search rule, path, message…",
        "aria-label": "Search violations",
      },
    });
    this.search.addEventListener("input", () => {
      clearTimeout(this.searchTimer);
      this.searchTimer = window.setTimeout(() => {
        nav.go({ q: this.search.value.trim() || undefined }, true);
      }, 150);
    });

    this.sev = el("select", { class: "toolbar-select", title: "Severity" }, [
      el("option", { text: "All severities", attrs: { value: "" } }),
      el("option", { text: "Errors", attrs: { value: "error" } }),
      el("option", { text: "Warnings", attrs: { value: "warn" } }),
    ]);

    const ruleCounts = new Map<number, number>();
    for (const v of data.violations) ruleCounts.set(v.rule, (ruleCounts.get(v.rule) ?? 0) + 1);
    this.rule = el("select", { class: "toolbar-select", title: "Rule" }, [
      el("option", { text: "All rules", attrs: { value: "" } }),
      ...data.rules.map((r, idx) =>
        el("option", {
          text: `${r} (${formatNumber(ruleCounts.get(idx) ?? 0)})`,
          attrs: { value: r },
        }),
      ),
    ]);

    const kinds = [...new Set(data.violations.map((v) => v.kind))].sort();
    this.kindSel = el("select", { class: "toolbar-select", title: "Kind" }, [
      el("option", { text: "All kinds", attrs: { value: "" } }),
      ...kinds.map((k) => el("option", { text: k, attrs: { value: k } })),
    ]);

    this.groupSel = el("select", { class: "toolbar-select", title: "Group by" }, [
      el("option", { text: "Group: Rule", attrs: { value: "rule" } }),
      el("option", { text: "Group: Folder", attrs: { value: "folder" } }),
      el("option", { text: "Group: File", attrs: { value: "file" } }),
    ]);

    if (data.workspacePackages?.length) {
      this.pkgSel = el("select", { class: "toolbar-select", title: "Workspace package" }, [
        el("option", { text: "All packages", attrs: { value: "" } }),
        ...data.workspacePackages.map((wp) =>
          el("option", { text: wp.name, attrs: { value: wp.name } }),
        ),
      ]);
    } else {
      this.pkgSel = null;
    }

    const anyFixable = data.violations.some((v) => v.fixable);
    this.fixBtn = anyFixable
      ? el("button", {
          class: "btn toggle",
          text: "Fixable only",
          title: "Show only violations that `oxcruise --fix` can fix",
        })
      : null;
    this.fixBtn?.addEventListener("click", () =>
      nav.go({ fixable: nav.state().fixable ? undefined : true }, true),
    );

    if (data.diff) {
      this.vdiffSel = el("select", { class: "toolbar-select", title: "Diff status" }, [
        el("option", { text: "All diff", attrs: { value: "all" } }),
        el("option", {
          text: `New (+${formatNumber(data.diff.addedViolations)})`,
          attrs: { value: "added" },
        }),
        el("option", {
          text: `Resolved (−${formatNumber(data.diff.resolvedViolations)})`,
          attrs: { value: "resolved" },
        }),
      ]);
    } else {
      this.vdiffSel = null;
    }

    const change = () =>
      nav.go(
        {
          sev: this.sev.value || undefined,
          rule: this.rule.value || undefined,
          kind: this.kindSel.value || undefined,
          pkg: this.pkgSel?.value || undefined,
          vdiff:
            this.vdiffSel && this.vdiffSel.value !== "all"
              ? (this.vdiffSel.value as ViolDiffFilter)
              : undefined,
          group:
            (this.groupSel.value as GroupBy) === "rule"
              ? undefined
              : (this.groupSel.value as GroupBy),
        },
        true,
      );
    this.sev.addEventListener("change", change);
    this.rule.addEventListener("change", change);
    this.kindSel.addEventListener("change", change);
    this.groupSel.addEventListener("change", change);
    this.pkgSel?.addEventListener("change", change);
    this.vdiffSel?.addEventListener("change", change);

    this.expandAll = el("button", { class: "btn", text: "Collapse all" });
    this.expandAll.addEventListener("click", () => {
      const all = [...this.body.querySelectorAll("details")];
      const shouldOpen = all.some((d) => !d.open);
      for (const d of all) d.open = shouldOpen;
      this.expandAll.textContent = shouldOpen ? "Collapse all" : "Expand all";
    });

    this.countEl = el("span", { class: "muted small v-count" });

    const toolbarChildren: HTMLElement[] = [this.search, this.sev, this.rule, this.kindSel];
    if (this.vdiffSel) toolbarChildren.push(this.vdiffSel);
    if (this.pkgSel) toolbarChildren.push(this.pkgSel);
    toolbarChildren.push(this.groupSel);
    if (this.fixBtn) toolbarChildren.push(this.fixBtn);
    toolbarChildren.push(this.expandAll, this.countEl);

    this.root.append(el("div", { class: "toolbar" }, toolbarChildren), this.body);
    host.append(this.root);
  }

  show(): void {
    const { model, nav } = this;
    const s = nav.state();
    const data = model.data;
    const groupBy: GroupBy = s.group ?? "rule";

    if (document.activeElement !== this.search) this.search.value = s.q ?? "";
    this.sev.value = s.sev ?? "";
    this.rule.value = s.rule ?? "";
    this.kindSel.value = s.kind ?? "";
    this.groupSel.value = groupBy;
    if (this.pkgSel) this.pkgSel.value = s.pkg ?? "";
    if (this.vdiffSel) this.vdiffSel.value = s.vdiff ?? "all";
    this.fixBtn?.classList.toggle("on", Boolean(s.fixable));

    const matched = filteredViolationIndices(model, s);
    this.countEl.textContent = `${formatNumber(matched.length)} of ${formatNumber(data.violations.length)}`;

    const groups = new Map<string, number[]>();
    for (const i of matched) {
      const v = data.violations[i];
      let key: string;
      if (groupBy === "rule") {
        key = data.rules[v.rule];
      } else if (groupBy === "folder") {
        const dir =
          v.from !== undefined ? model.modDir[v.from] : v.file ? model.nearestDirOfPath(v.file) : 0;
        key = model.dirPaths[dir] || "(project root)";
      } else {
        key = v.from !== undefined ? model.modPaths[v.from] : (v.file ?? "(project)");
      }
      const list = groups.get(key);
      if (list) list.push(i);
      else groups.set(key, [i]);
    }

    const nodes: HTMLElement[] = [];
    if (groups.size === 0) {
      nodes.push(
        el("p", {
          class: "muted",
          text:
            data.violations.length === 0 ? "No violations." : "No violation matches the filters.",
        }),
      );
    }

    const sortedGroups = [...groups].sort(
      (a, b) => b[1].length - a[1].length || (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0),
    );
    let rendered = 0;
    for (const [label, list] of sortedGroups) {
      if (rendered >= MAX_RENDERED_ITEMS) break;
      const room = MAX_RENDERED_ITEMS - rendered;
      const shown = list.slice(0, room);
      rendered += shown.length;
      let errs = 0;
      let warns = 0;
      for (const i of list) {
        if (data.violations[i].level === "error") errs++;
        else warns++;
      }
      const det = el("details", { class: "v-group" }, [
        el("summary", { class: "v-group-head" }, [
          el("span", { class: "v-group-title", text: label }),
          ...(errs
            ? [
                el("span", {
                  class: "badge bad",
                  text: `${formatNumber(errs)} error${errs === 1 ? "" : "s"}`,
                }),
              ]
            : []),
          ...(warns
            ? [el("span", { class: "badge warn", text: `${formatNumber(warns)} warn` })]
            : []),
        ]),
        el(
          "ul",
          { class: "plain" },
          shown.map((i) => this.item(i)),
        ),
        ...(list.length > shown.length
          ? [
              el("p", {
                class: "muted",
                text: `and ${formatNumber(list.length - shown.length)} more`,
              }),
            ]
          : []),
      ]);
      det.open = true;
      nodes.push(det);
    }
    if (matched.length > rendered) {
      nodes.push(
        el("p", {
          class: "muted",
          text: `Showing first ${formatNumber(rendered)} of ${formatNumber(matched.length)} matching violations — refine filters to see more.`,
        }),
      );
    }
    this.expandAll.textContent = "Collapse all";
    this.body.replaceChildren(...nodes);
  }

  private item(i: number): HTMLElement {
    const { model, nav } = this;
    const v = model.data.violations[i];
    const ruleName = model.data.rules[v.rule];
    const from = v.from !== undefined ? model.modPaths[v.from] : (v.file ?? "");
    const loc = v.line ? `:${v.line}` : "";
    const to = v.to !== undefined ? ` → ${model.modPaths[v.to]}` : v.toName ? ` → ${v.toName}` : "";
    let chainNote = "";
    if (v.dirs?.length) {
      chainNote = ` · folder cycle of ${formatNumber(v.dirs.length)}`;
    } else if (v.path?.length) {
      chainNote =
        v.kind === "reachability"
          ? ` · path of ${formatNumber(Math.max(1, v.path.length - 1))} hops`
          : ` · cycle of ${formatNumber(v.path.length)}`;
    }

    const copyLocBtn = el("button", { class: "icon-btn", title: "Copy path:line" }, [icon("copy")]);
    copyLocBtn.addEventListener("click", (e) => {
      e.stopPropagation();
      copyText(`${from}${loc}`, nav, "Copied location");
    });

    const copyIgnoreBtn = el("button", {
      class: "icon-btn",
      text: "ignore",
      title: "Copy oxcruise-ignore comment",
    });
    copyIgnoreBtn.addEventListener("click", (e) => {
      e.stopPropagation();
      copyText(ignoreDirective(ruleName, v.kind), nav, "Copied directive");
    });

    const actions = el("div", { class: "v-actions" }, [copyLocBtn, copyIgnoreBtn]);

    const vd = model.violDiff(i);
    const li = el(
      "li",
      { class: `clickable v-item${vd === VIOL_DIFF_RESOLVED ? " v-resolved" : ""}` },
      [
        el("span", { class: `dot sev-${v.level}`, title: v.level }),
        el("div", { class: "v-body" }, [
          el("div", { class: "v-msg" }, [
            el("span", { text: v.message }),
            ...(vd === VIOL_DIFF_ADDED ? [el("span", { class: "badge bad", text: "+ New" })] : []),
            ...(vd === VIOL_DIFF_RESOLVED
              ? [el("span", { class: "badge ok", text: "− Resolved" })]
              : []),
            ...(v.fixable ? [el("span", { class: "badge ok", text: "fixable" })] : []),
          ]),
          el("div", {
            class: "muted small",
            text: `${ruleName} · ${from}${loc}${to}${chainNote}`,
          }),
        ]),
        actions,
      ],
    );
    li.addEventListener("click", () => openViolationInGraph(model, nav, i));
    return li;
  }
}
