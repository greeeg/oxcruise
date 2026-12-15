import type { Model } from "../data/model";
import type { Nav } from "../state/nav";
import type { GroupBy, ViewState } from "../state/state";
import { copyText, el, icon, ignoreDirective } from "../ui/ui";

/** Return violation indices matching the active filters in `s`. */
export function filteredViolationIndices(model: Model, s: ViewState): number[] {
  const data = model.data;
  const q = (s.q ?? "").trim().toLowerCase();
  const words = q ? q.split(/\s+/).filter(Boolean) : [];
  const out: number[] = [];
  data.violations.forEach((v, i) => {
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

/** Triageable violations list with search, filters, grouping, and quick copy/editor actions. */
export class ViolationsView {
  readonly root = el("div", { class: "violations" });
  private searchTimer = 0;

  constructor(
    host: HTMLElement,
    private readonly model: Model,
    private readonly nav: Nav,
  ) {
    host.append(this.root);
  }

  show(): void {
    const { model, nav } = this;
    const s = nav.state();
    const data = model.data;
    const groupBy: GroupBy = s.group ?? "rule";

    // Filter controls
    const search = el("input", {
      class: "toolbar-input",
      attrs: {
        type: "search",
        placeholder: "Search rule, path, message…",
        "aria-label": "Search violations",
        value: s.q ?? "",
      },
    });
    search.addEventListener("input", () => {
      clearTimeout(this.searchTimer);
      this.searchTimer = window.setTimeout(() => {
        nav.go({ q: search.value.trim() || undefined }, true);
      }, 150);
    });

    const sev = el("select", { class: "toolbar-select", title: "Severity" }, [
      el("option", { text: "All severities", attrs: { value: "" } }),
      el("option", { text: "Errors", attrs: { value: "error" } }),
      el("option", { text: "Warnings", attrs: { value: "warn" } }),
    ]);
    sev.value = s.sev ?? "";

    const ruleCounts = new Map<number, number>();
    for (const v of data.violations) ruleCounts.set(v.rule, (ruleCounts.get(v.rule) ?? 0) + 1);
    const rule = el("select", { class: "toolbar-select", title: "Rule" }, [
      el("option", { text: "All rules", attrs: { value: "" } }),
      ...data.rules.map((r, idx) =>
        el("option", { text: `${r} (${ruleCounts.get(idx) ?? 0})`, attrs: { value: r } }),
      ),
    ]);
    rule.value = s.rule ?? "";

    const kinds = [...new Set(data.violations.map((v) => v.kind))].sort();
    const kindSel = el("select", { class: "toolbar-select", title: "Kind" }, [
      el("option", { text: "All kinds", attrs: { value: "" } }),
      ...kinds.map((k) => el("option", { text: k, attrs: { value: k } })),
    ]);
    kindSel.value = s.kind ?? "";

    const groupSel = el("select", { class: "toolbar-select", title: "Group by" }, [
      el("option", { text: "Group: Rule", attrs: { value: "rule" } }),
      el("option", { text: "Group: Folder", attrs: { value: "folder" } }),
      el("option", { text: "Group: File", attrs: { value: "file" } }),
    ]);
    groupSel.value = groupBy;

    let pkgSel: HTMLSelectElement | null = null;
    if (data.workspacePackages?.length) {
      pkgSel = el("select", { class: "toolbar-select", title: "Workspace package" }, [
        el("option", { text: "All packages", attrs: { value: "" } }),
        ...data.workspacePackages.map((wp) =>
          el("option", { text: wp.name, attrs: { value: wp.name } }),
        ),
      ]);
      pkgSel.value = s.pkg ?? "";
    }

    const anyFixable = data.violations.some((v) => v.fixable);
    const fixBtn = anyFixable
      ? el("button", {
          class: `btn toggle${s.fixable ? " on" : ""}`,
          text: "Fixable only",
          title: "Show only violations that `oxcruise --fix` can fix",
        })
      : null;
    fixBtn?.addEventListener("click", () =>
      nav.go({ fixable: s.fixable ? undefined : true }, true),
    );

    const change = () =>
      nav.go(
        {
          sev: sev.value || undefined,
          rule: rule.value || undefined,
          kind: kindSel.value || undefined,
          pkg: pkgSel?.value || undefined,
          group: (groupSel.value as GroupBy) === "rule" ? undefined : (groupSel.value as GroupBy),
        },
        true,
      );
    sev.addEventListener("change", change);
    rule.addEventListener("change", change);
    kindSel.addEventListener("change", change);
    groupSel.addEventListener("change", change);
    pkgSel?.addEventListener("change", change);

    const matched = filteredViolationIndices(model, s);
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

    const body = el("div", { class: "groups" });
    const expandAll = el("button", { class: "btn", text: "Collapse all" });
    expandAll.addEventListener("click", () => {
      const all = [...body.querySelectorAll("details")];
      const shouldOpen = all.some((d) => !d.open);
      for (const d of all) d.open = shouldOpen;
      expandAll.textContent = shouldOpen ? "Collapse all" : "Expand all";
    });

    if (groups.size === 0) {
      body.append(
        el("p", {
          class: "muted",
          text:
            data.violations.length === 0 ? "No violations." : "No violation matches the filters.",
        }),
      );
    }

    const sortedGroups = [...groups].sort(
      (a, b) => b[1].length - a[1].length || a[0].localeCompare(b[0]),
    );
    for (const [label, list] of sortedGroups) {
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
            ? [el("span", { class: "badge bad", text: `${errs} error${errs === 1 ? "" : "s"}` })]
            : []),
          ...(warns ? [el("span", { class: "badge warn", text: `${warns} warn` })] : []),
        ]),
        el(
          "ul",
          { class: "plain" },
          list.slice(0, 500).map((i) => this.item(i)),
        ),
        ...(list.length > 500
          ? [el("p", { class: "muted", text: `and ${list.length - 500} more` })]
          : []),
      ]);
      det.open = true;
      body.append(det);
    }

    const toolbarChildren: HTMLElement[] = [search, sev, rule, kindSel];
    if (pkgSel) toolbarChildren.push(pkgSel);
    toolbarChildren.push(groupSel);
    if (fixBtn) toolbarChildren.push(fixBtn);
    toolbarChildren.push(
      expandAll,
      el("span", {
        class: "muted small v-count",
        text: `${matched.length} of ${data.violations.length}`,
      }),
    );

    const activeWasSearch = document.activeElement === this.root.querySelector(".toolbar-input");
    this.root.replaceChildren(el("div", { class: "toolbar" }, toolbarChildren), body);
    if (activeWasSearch) {
      search.focus();
      search.setSelectionRange(search.value.length, search.value.length);
    }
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
      chainNote = ` · folder cycle of ${v.dirs.length}`;
    } else if (v.path?.length) {
      chainNote =
        v.kind === "reachability"
          ? ` · path of ${Math.max(1, v.path.length - 1)} hops`
          : ` · cycle of ${v.path.length}`;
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

    const li = el("li", { class: "clickable v-item" }, [
      el("span", { class: `dot sev-${v.level}`, title: v.level }),
      el("div", { class: "v-body" }, [
        el("div", { class: "v-msg" }, [
          el("span", { text: v.message }),
          ...(v.fixable ? [el("span", { class: "badge ok", text: "fixable" })] : []),
        ]),
        el("div", {
          class: "muted small",
          text: `${ruleName} · ${from}${loc}${to}${chainNote}`,
        }),
      ]),
      actions,
    ]);
    li.addEventListener("click", () => openViolationInGraph(model, nav, i));
    return li;
  }
}
