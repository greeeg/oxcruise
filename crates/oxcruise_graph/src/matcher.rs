use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

/// Matches `/`-separated paths relative to the cruise root against many globs at once.
///
/// Globs use `*` within a segment and `**` across segments. A bare directory glob like
/// `src/legacy` also matches everything beneath it (`src/legacy/**`); a trailing `/**` matches
/// only descendants and a trailing `*` or `?` matches only that segment. A leading `!` negates a
/// glob, as in the rule patterns: a path matches when some positive glob matches and no negated
/// one does, and a list of only negations means "everything except".
#[derive(Debug, Clone)]
pub struct PathMatcher {
    positive: GlobSet,
    negative: GlobSet,
    /// When `only_dir_globstars` is true, precompiled matcher for `prunes_dir(dir)` without
    /// allocating `format!("{dir}/")`.
    dir_prune: Option<GlobSet>,
    has_negations: bool,
    /// No positive glob: the negated ones then select everything else.
    only_negations: bool,
    /// True when there are positive patterns, no negations, and every positive pattern ends with
    /// `/**`, so any file inside a non-pruned directory is guaranteed not to match.
    only_dir_globstars: bool,
    empty: bool,
}

impl Default for PathMatcher {
    fn default() -> Self {
        Self::new::<&str>(&[]).expect("empty matcher")
    }
}

impl PathMatcher {
    pub fn new<S: AsRef<str>>(patterns: &[S]) -> Result<Self, String> {
        let (mut positive, mut negative) = (GlobSetBuilder::new(), GlobSetBuilder::new());
        let mut dir_prune_builder = GlobSetBuilder::new();
        let mut any_positive = false;
        let mut any_negative = false;
        let mut all_dir_globstars = true;
        for p in patterns {
            let (set, g, is_pos) = match p.as_ref().strip_prefix('!') {
                Some(neg) => {
                    any_negative = true;
                    (&mut negative, neg, false)
                }
                None => {
                    any_positive = true;
                    (&mut positive, p.as_ref(), true)
                }
            };
            let g = g.strip_prefix("./").unwrap_or(g);
            let normalized = normalize_glob(g);
            let g = normalized.as_str();
            if is_pos {
                if let Some(dir_pat) = g.strip_suffix("/**")
                    && !dir_pat.is_empty()
                    && !dir_pat.ends_with('\\')
                    && dir_pat != "**"
                    && !dir_pat.ends_with("/**")
                    && !(dir_pat.contains('{') && dir_pat.contains("**"))
                {
                    if let Ok(dg) = GlobBuilder::new(dir_pat)
                        .literal_separator(true)
                        .backslash_escape(true)
                        .build()
                    {
                        dir_prune_builder.add(dg);
                    } else {
                        all_dir_globstars = false;
                    }
                    if let Ok(pg) = GlobBuilder::new(g)
                        .literal_separator(true)
                        .backslash_escape(true)
                        .build()
                    {
                        dir_prune_builder.add(pg);
                    } else {
                        all_dir_globstars = false;
                    }
                } else {
                    all_dir_globstars = false;
                }
            }
            let mut pats = vec![g.to_string()];
            if !g.is_empty() && !g.ends_with("/**") && !ends_with_unescaped_wildcard(g) {
                pats.push(format!("{}/**", g.trim_end_matches('/')));
            }
            for pat in pats {
                let glob = GlobBuilder::new(&pat)
                    .literal_separator(true)
                    // globs use `/`; `\` escapes on every platform (globset's Windows default is off)
                    .backslash_escape(true)
                    .build()
                    .map_err(|e| format!("invalid glob `{g}`: {e}"))?;
                set.add(glob);
            }
        }
        let only_dir_globstars = any_positive && !any_negative && all_dir_globstars;
        let dir_prune = if only_dir_globstars {
            Some(dir_prune_builder.build().map_err(|e| e.to_string())?)
        } else {
            None
        };
        Ok(Self {
            positive: positive.build().map_err(|e| e.to_string())?,
            negative: negative.build().map_err(|e| e.to_string())?,
            dir_prune,
            has_negations: any_negative,
            only_negations: !patterns.is_empty() && !any_positive,
            only_dir_globstars,
            empty: patterns.is_empty(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.empty
    }

    pub fn is_match(&self, path: &str) -> bool {
        !self.empty
            && (self.only_negations || self.positive.is_match(path))
            && !self.negative.is_match(path)
    }

    /// Match when any candidate matches a positive pattern (or there are only negations) and no
    /// candidate matches a negated pattern.
    pub fn is_match_any(&self, candidates: &[&str]) -> bool {
        if self.empty || candidates.is_empty() {
            return false;
        }
        let included = self.only_negations || candidates.iter().any(|c| self.positive.is_match(c));
        included && !candidates.iter().any(|c| self.negative.is_match(c))
    }

    /// Whether every positive pattern ends with `/**` and there are no negations, meaning no
    /// direct file inside a non-pruned directory can match.
    #[inline]
    pub fn only_dir_globstars(&self) -> bool {
        self.only_dir_globstars
    }

    /// Whether a directory at `dir` (without trailing `/`) can be pruned without descending.
    ///
    /// Returns `false` when negated patterns are present so a descendant can still be re-included.
    pub fn prunes_dir(&self, dir: &str) -> bool {
        if self.empty || self.has_negations {
            return false;
        }
        if let Some(dp) = &self.dir_prune {
            return dp.is_match(dir);
        }
        if self.positive.is_match(dir) {
            return true;
        }
        let mut with_slash = String::with_capacity(dir.len() + 1);
        with_slash.push_str(dir);
        with_slash.push('/');
        self.positive.is_match(&with_slash)
    }
}

fn normalize_glob(g: &str) -> String {
    if !g.contains(['[', '}']) {
        return g.to_string();
    }
    let bytes = g.as_bytes();
    let mut out = String::with_capacity(g.len());
    let mut brace_depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            out.push('\\');
            let Some(ch) = g[i + 1..].chars().next() else {
                break;
            };
            out.push(ch);
            i += 1 + ch.len_utf8();
            continue;
        }
        if bytes[i] == b'{' {
            brace_depth += 1;
            out.push('{');
            i += 1;
            continue;
        }
        if bytes[i] == b'}' {
            if brace_depth > 0 {
                brace_depth -= 1;
                out.push('}');
            } else {
                out.push_str("\\}");
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'[' {
            let mut close = None;
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    let Some(ch) = g[j + 1..].chars().next() else {
                        break;
                    };
                    j += 1 + ch.len_utf8();
                    continue;
                }
                if bytes[j] == b']' {
                    close = Some(j);
                    break;
                }
                let Some(ch) = g[j..].chars().next() else {
                    break;
                };
                j += ch.len_utf8();
            }
            if let Some(end) = close {
                out.push_str(&g[i..=end]);
                i = end + 1;
            } else {
                out.push_str("\\[");
                i += 1;
            }
            continue;
        }
        let Some(ch) = g[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn ends_with_unescaped_wildcard(g: &str) -> bool {
    let bytes = g.as_bytes();
    let Some(&last) = bytes.last() else {
        return false;
    };
    if last != b'*' && last != b'?' {
        return false;
    }
    let backslashes = bytes[..bytes.len() - 1]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count();
    backslashes % 2 == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        let m = PathMatcher::new(&["src/*.ts", "lib"]).unwrap();
        assert!(m.is_match("src/a.ts"));
        assert!(!m.is_match("src/deep/a.ts"));
        assert!(m.is_match("lib"));
        assert!(m.is_match("lib/deep/a.ts"));
        assert!(!m.is_match("library/a.ts"));
        let m = PathMatcher::new(&["**/*.test.ts"]).unwrap();
        assert!(m.is_match("a/b/c.test.ts"));
        assert!(m.is_match("c.test.ts"));
    }

    #[test]
    fn negation_follows_the_rule_patterns() {
        let m = PathMatcher::new(&["src/**", "!src/keep/**"]).unwrap();
        assert!(m.is_match("src/a.ts"));
        assert!(!m.is_match("src/keep/a.ts"));
        assert!(!m.is_match("lib/a.ts"));
        // only negations: everything except
        let m = PathMatcher::new(&["!src/keep"]).unwrap();
        assert!(m.is_match("lib/a.ts"));
        assert!(!m.is_match("src/keep/deep/a.ts"));
    }

    #[test]
    fn empty_and_invalid() {
        assert!(!PathMatcher::default().is_match("anything"));
        assert!(PathMatcher::new(&["a/[z-a]"]).is_err());
        let literal = PathMatcher::new(&["a/[b"]).unwrap();
        assert!(literal.is_match("a/[b"));
        assert!(!literal.is_match("a/b"));
    }

    #[test]
    fn prunes_dir_handles_globstar_and_negations() {
        let m = PathMatcher::new(&["dist/**", "src/generated"]).unwrap();
        assert!(!m.only_dir_globstars());
        assert!(m.prunes_dir("dist"));
        assert!(m.prunes_dir("src/generated"));
        assert!(!m.prunes_dir("src"));
        let dir_only = PathMatcher::new(&["packages/twenty-apps/**", "**/dist/**"]).unwrap();
        assert!(dir_only.only_dir_globstars());
        assert!(dir_only.prunes_dir("packages/twenty-apps"));
        assert!(dir_only.prunes_dir("packages/a/dist"));
        assert!(dir_only.prunes_dir("dist"));
        assert!(!dir_only.prunes_dir("packages/a/src"));
        let neg = PathMatcher::new(&["src/**", "!src/keep/**"]).unwrap();
        assert!(!neg.only_dir_globstars());
        assert!(!neg.prunes_dir("src"));
        // Repeated trailing `/**`, brace-nested globstars, and bare `**/**` fall back to
        // file-level checks so `only_dir_globstars` never skips matching direct child files.
        let repeated = PathMatcher::new(&["src/**/**"]).unwrap();
        assert!(!repeated.only_dir_globstars());
        assert!(repeated.is_match("src/index.ts"));
        assert!(repeated.prunes_dir("src"));
        let brace_nested = PathMatcher::new(&["src/{**,foo}/**"]).unwrap();
        assert!(!brace_nested.only_dir_globstars());
        assert!(brace_nested.is_match("src/sub/index.ts"));
        let all = PathMatcher::new(&["**/**"]).unwrap();
        assert!(!all.only_dir_globstars());
    }

    #[test]
    fn is_match_any_applies_exclusions_across_all_candidates() {
        let only_neg = PathMatcher::new(&["!@acme/b"]).unwrap();
        assert!(only_neg.is_match_any(&["@acme/a", "packages/a"]));
        assert!(!only_neg.is_match_any(&["@acme/b", "packages/b"]));

        let mixed = PathMatcher::new(&["packages/*", "!@acme/b"]).unwrap();
        assert!(mixed.is_match_any(&["@acme/a", "packages/a"]));
        assert!(!mixed.is_match_any(&["@acme/b", "packages/b"]));

        let mixed_dir = PathMatcher::new(&["@acme/*", "!packages/b"]).unwrap();
        assert!(mixed_dir.is_match_any(&["@acme/a", "packages/a"]));
        assert!(!mixed_dir.is_match_any(&["@acme/b", "packages/b"]));

        assert!(!PathMatcher::default().is_match_any(&["@acme/a", "packages/a"]));
    }
}
