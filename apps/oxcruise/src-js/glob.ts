/**
 * Glob to RegExp with the same meaning as the Rust `pattern` module: `*` stays inside a path
 * segment, `**` crosses segments, `{a,b}` alternates, and a glob also matches everything
 * below a directory it matches (`src/db` matches `src/db/query.ts`). `[abc]`, `[a-z]` and `[!a]`
 * are classes, and a backslash makes the next character literal. `tests/fixtures/glob-cases.json`
 * holds cases that the Rust matchers run as well.
 */

/** The regex body for `glob`, without anchors. */
function body(glob: string, exact = false, topLevel = true): string {
  let g = topLevel ? glob.replace(/^\.\//, "") : glob;
  if (!exact && g.length > 1) g = g.replace(/\/+$/, "");
  let out = "";
  let endsWithGlobstarDir = false;
  let endsWithWildcard = false;
  for (let i = 0; i < g.length; i++) {
    const c = g[i]!;
    endsWithGlobstarDir = false;
    endsWithWildcard = false;
    if (c === "*" && g[i + 1] === "*") {
      const atSegmentStart = i === 0 || g[i - 1] === "/";
      if (atSegmentStart && g[i + 2] === "/") {
        out += "(?:.*/)?";
        i += 2;
      } else if (i > 0 && g[i - 1] === "/" && i + 2 === g.length) {
        out += ".*";
        endsWithGlobstarDir = true;
        i += 1;
      } else {
        out += ".*";
        endsWithWildcard = true;
        i += 1;
      }
    } else if (c === "*") {
      out += "[^/]*";
      endsWithWildcard = true;
    } else if (c === "?") {
      out += "[^/]";
      endsWithWildcard = true;
    } else if (c === "[") {
      const close = g.indexOf("]", i);
      if (close < 0) out += "\\[";
      else {
        out += g.slice(i, close + 1).replace("[!", "[^/");
        i = close;
      }
    } else if (c === "\\" && i + 1 < g.length) {
      out += g[++i]!.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    } else if (c === "{") {
      const close = g.indexOf("}", i);
      if (close < 0) out += "\\{";
      else {
        out += `(?:${g
          .slice(i + 1, close)
          .split(",")
          .map((alt) => body(alt, true, false))
          .join("|")})`;
        i = close;
      }
    } else out += c.replace(/[.+^$()|[\]\\}]/g, "\\$&");
  }
  return endsWithGlobstarDir || endsWithWildcard || exact ? out : `${out}(?:/.*)?`;
}

export function globToRegExp(glob: string): RegExp {
  return new RegExp(`^${body(glob)}$`);
}

const compiled = new Map<string, RegExp>();
const CACHE_LIMIT = 512;

/** `globToRegExp` for callers that test many paths against few globs. The regexes are not global, so sharing them is safe. */
function cachedRegExp(glob: string): RegExp {
  let re = compiled.get(glob);
  if (!re) {
    if (compiled.size >= CACHE_LIMIT) compiled.clear();
    re = globToRegExp(glob);
    compiled.set(glob, re);
  }
  return re;
}

/** Compile `glob` into a cached `RegExp` (matching Rust `pattern.rs` semantics). */
export function compileGlob(glob: string): RegExp {
  return cachedRegExp(glob);
}

/**
 * Compile one or more globs (with optional leading `!` negation) into a path predicate.
 * Matches Rust `PathPatterns::is_match`: an empty list matches nothing; a negation-only list
 * matches everything except the negated globs.
 */
export function compilePathFilter(paths: string | readonly string[]): (path: string) => boolean {
  const list = Array.isArray(paths) ? paths : [paths as string];
  if (list.length === 0) return () => false;
  const positives: RegExp[] = [];
  const negatives: RegExp[] = [];
  for (const raw of list) {
    if (raw.startsWith("!")) negatives.push(compileGlob(raw.slice(1)));
    else positives.push(compileGlob(raw));
  }
  return (p: string) => {
    const posOk = positives.length === 0 || positives.some((r) => r.test(p));
    return posOk && !negatives.some((r) => r.test(p));
  };
}

export function matchesGlob(glob: string, path: string): boolean {
  if (glob.startsWith("!")) return !cachedRegExp(glob.slice(1)).test(path);
  return cachedRegExp(glob).test(path);
}
