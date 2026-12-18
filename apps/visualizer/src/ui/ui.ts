import type { Model } from "../data/model";
import type { Nav } from "../state/nav";
export { formatNumber } from "./format";

/** Small DOM helpers shared by the views. */

export function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  props: { class?: string; text?: string; title?: string; attrs?: Record<string, string> } = {},
  children: (Node | string)[] = [],
): HTMLElementTagNameMap[K] {
  const e = document.createElement(tag);
  if (props.class) e.className = props.class;
  if (props.text !== undefined) e.textContent = props.text;
  if (props.title) e.setAttribute("data-tip", props.title);
  for (const [k, v] of Object.entries(props.attrs ?? {})) e.setAttribute(k, v);
  e.append(...children);
  return e;
}

/** One tooltip for the whole page, handling both SVG hover tips and `[data-tip]` elements. */
export class Tooltip {
  private readonly node = el("div", { class: "tooltip" });
  private activeEl: Element | null = null;
  private width = 0;
  private height = 0;
  constructor() {
    this.node.hidden = true;
    document.body.append(this.node);
    this.bindGlobal();
  }
  private bindGlobal(): void {
    document.addEventListener("pointerover", (e) => {
      const target = e.target instanceof Element ? e.target.closest("[data-tip]") : null;
      if (!target || target === this.activeEl) return;
      const text = target.getAttribute("data-tip");
      if (!text) return;
      this.activeEl = target;
      const r = target.getBoundingClientRect();
      this.show(r.left, r.bottom - 6, text.split("\n"));
    });
    document.addEventListener("pointerout", (e) => {
      if (!this.activeEl) return;
      const related =
        e.relatedTarget instanceof Element ? e.relatedTarget.closest("[data-tip]") : null;
      if (related !== this.activeEl) {
        this.activeEl = null;
        this.hide();
      }
    });
    document.addEventListener("pointerdown", () => {
      if (this.activeEl) {
        this.activeEl = null;
        this.hide();
      }
    });
    window.addEventListener(
      "scroll",
      () => {
        if (this.activeEl) {
          this.activeEl = null;
          this.hide();
        }
      },
      true,
    );
  }
  show(x: number, y: number, lines: string[]): void {
    this.node.replaceChildren(
      ...lines.map((l, i) => el("div", { class: i === 0 ? "tip-title" : "tip-line", text: l })),
    );
    this.node.hidden = false;
    const r = this.node.getBoundingClientRect();
    this.width = r.width;
    this.height = r.height;
    this.move(x, y);
  }
  /** Reposition an already-shown tooltip without rebuilding DOM or forcing layout. */
  move(x: number, y: number): void {
    if (this.node.hidden) return;
    const left = Math.min(x + 14, window.innerWidth - this.width - 8);
    const top = Math.min(y + 14, window.innerHeight - this.height - 8);
    this.node.style.transform = `translate(${Math.max(8, left)}px, ${Math.max(8, top)}px)`;
  }
  hide(): void {
    this.node.hidden = true;
  }
}

/** A short message at the bottom of the page, with an optional button. */
export class Toast {
  private readonly node = el("div", { class: "toast", attrs: { role: "status" } });
  private timer = 0;
  constructor() {
    this.node.hidden = true;
    document.body.append(this.node);
  }
  show(text: string, action?: { label: string; run: () => void }): void {
    const children: (Node | string)[] = [text];
    if (action) {
      const b = el("button", { class: "btn", text: action.label });
      b.addEventListener("click", () => {
        this.hide();
        action.run();
      });
      children.push(b);
    }
    this.node.replaceChildren(...children);
    this.node.hidden = false;
    clearTimeout(this.timer);
    this.timer = window.setTimeout(() => this.hide(), 4000);
  }
  hide(): void {
    this.node.hidden = true;
  }
}

/** Copy text to clipboard (with textarea fallback for `file://` origins) and show a toast. */
export function copyText(text: string, nav: Nav, label = "Copied"): void {
  const done = () => nav.toast(`${label}: ${text.length > 72 ? `${text.slice(0, 72)}…` : text}`);
  if (navigator.clipboard?.writeText) {
    navigator.clipboard.writeText(text).then(done, () => {
      fallbackCopy(text);
      done();
    });
  } else {
    fallbackCopy(text);
    done();
  }
}

function fallbackCopy(text: string): void {
  const ta = document.createElement("textarea");
  ta.value = text;
  ta.style.position = "fixed";
  ta.style.opacity = "0";
  document.body.append(ta);
  ta.select();
  try {
    document.execCommand("copy");
  } finally {
    ta.remove();
  }
}

/** Ready-to-paste oxcruise ignore directive for a violation. */
export function ignoreDirective(rule: string, kind: string): string {
  if (kind === "module" || kind === "file") {
    return `// oxcruise-ignore-file ${rule} -- reason`;
  }
  return `// oxcruise-ignore-next-line ${rule} -- reason`;
}

/** Human-readable instability label and severity class for a 0..1 ratio. */
export function instabilityMeta(value: number): {
  pct: number;
  label: "Stable" | "Moderate" | "Unstable";
  cls: "low" | "mid" | "high";
} {
  const pct = Math.round(value * 100);
  if (value >= 0.75) return { pct, label: "Unstable", cls: "high" };
  if (value >= 0.45) return { pct, label: "Moderate", cls: "mid" };
  return { pct, label: "Stable", cls: "low" };
}

/** Accessible categorical palette for architecture layers. */
export const LAYER_COLORS = [
  "#2563eb",
  "#7c3aed",
  "#0d9488",
  "#d97706",
  "#db2777",
  "#059669",
  "#4f46e5",
  "#dc2626",
] as const;

export function layerColor(index: number): string {
  if (index < 0) return "var(--line)";
  return LAYER_COLORS[index % LAYER_COLORS.length];
}

const ICONS = {
  folder:
    "M1.5 3.5A1 1 0 0 1 2.5 2.5h3.2l1.3 1.5h6.5a1 1 0 0 1 1 1v7a1 1 0 0 1-1 1h-11a1 1 0 0 1-1-1z",
  file: "M3.5 1.5h5.6l3.4 3.4v9.1a.5.5 0 0 1-.5.5h-8.5a.5.5 0 0 1-.5-.5v-12a.5.5 0 0 1 .5-.5zM9 1.8V5h3.2",
  search: "M7 12.2a5.2 5.2 0 1 0 0-10.4 5.2 5.2 0 0 0 0 10.4zM10.8 10.8l3.4 3.4",
  collapse: "M2.5 5.5h8.5v8h-8.5zM5.5 5.5v-3h8v8h-2.5M4.5 9.5h4.5",
  package: "M8 1.5l6 3v7l-6 3-6-3v-7zM2 4.5l6 3 6-3M8 7.5v7",
  copy: "M5.5 5.5h7v8h-7zM3.5 10.5h-1v-8h7v1",
  path: "M3 13a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3zM13 6a1.5 1.5 0 1 0 0-3 1.5 1.5 0 0 0 0 3zM4.5 11.5C8 11.5 8 4.5 11.5 4.5",
  download: "M8 2.5v8M5 7.5l3 3 3-3M2.5 12.5h11",
  sidebarLeft: "M2 2.5h12v11H2zM6 2.5v11",
  sidebarRight: "M2 2.5h12v11H2zM10 2.5v11",
  sliders: "M2.5 4h11M2.5 8h11M2.5 12h11M5.5 2.5v3M10.5 6.5v3M6.5 10.5v3",
  link: "M6.5 9.5l3-3M5 7.5L3.5 9a2.1 2.1 0 0 0 3 3L8 10.5M11 8.5L12.5 7a2.1 2.1 0 0 0-3-3L8 5.5",
  error: "M8 2a6 6 0 1 0 0 12A6 6 0 0 0 8 2zM5.8 5.8l4.4 4.4M10.2 5.8l-4.4 4.4",
  warning: "M8 2L14 13.5H2zM8 6.5v3.2M8 11.5v.5",
  eyeOff:
    "M2.5 2.5l11 11M6.3 6.3a2.4 2.4 0 0 0 3.4 3.4M2 8s2.3-4 6-4c1.2 0 2.3.4 3.2 1M14 8s-2.3 4-6 4c-1.2 0-2.3-.4-3.2-1",
  bookmark: "M4 2.5h8v11.5L8 11l-4 3z",
  bolt: "M9 1.5L3.5 9h4.5L7 14.5 12.5 7H8z",
  layers: "M8 2L14 5.5 8 9 2 5.5zM2 8.5L8 12l6-3.5M2 11.5L8 15l6-3.5",
  gitBranch:
    "M5 2.5a1.5 1.5 0 1 0 0 3 1.5 1.5 0 0 0 0-3zM11 4.5a1.5 1.5 0 1 0 0 3 1.5 1.5 0 0 0 0-3zM5 10.5a1.5 1.5 0 1 0 0 3 1.5 1.5 0 0 0 0-3zM5 5.5v5M11 7.5c0 2-1.5 3-6 3",
  chevronDown: "M4.5 6.5L8 10l3.5-3.5",
} as const;

/** A small outline icon that follows the text colour. */
export function icon(kind: keyof typeof ICONS): SVGSVGElement {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("class", `icon icon-${kind}`);
  svg.setAttribute("aria-hidden", "true");
  const path = document.createElementNS(ns, "path");
  path.setAttribute("d", ICONS[kind]);
  svg.append(path);
  return svg;
}

/** The icon of a node: a folder, a package or a file. */
export function nodeIcon(model: Model, node: number): SVGSVGElement {
  if (model.isDir(node)) return icon("folder");
  return icon(model.data.modules.kind[model.modOf(node)] === 1 ? "package" : "file");
}
