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
    has_negations: bool,
    /// No positive glob: the negated ones then select everything else.
    only_negations: bool,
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
        let mut any_positive = false;
        let mut any_negative = false;
        for p in patterns {
            let (set, g) = match p.as_ref().strip_prefix('!') {
                Some(neg) => {
                    any_negative = true;
                    (&mut negative, neg)
                }
                None => {
                    any_positive = true;
                    (&mut positive, p.as_ref())
                }
            };
            let g = g.strip_prefix("./").unwrap_or(g);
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
        Ok(Self {
            positive: positive.build().map_err(|e| e.to_string())?,
            negative: negative.build().map_err(|e| e.to_string())?,
            has_negations: any_negative,
            only_negations: !patterns.is_empty() && !any_positive,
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

    /// Whether a directory at `dir` (without trailing `/`) can be pruned without descending.
    ///
    /// Returns `false` when negated patterns are present so a descendant can still be re-included.
    pub fn prunes_dir(&self, dir: &str) -> bool {
        if self.empty || self.has_negations {
            return false;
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
        assert!(PathMatcher::new(&["a/[b"]).is_err());
    }

    #[test]
    fn prunes_dir_handles_globstar_and_negations() {
        let m = PathMatcher::new(&["dist/**", "src/generated"]).unwrap();
        assert!(m.prunes_dir("dist"));
        assert!(m.prunes_dir("src/generated"));
        assert!(!m.prunes_dir("src"));
        let neg = PathMatcher::new(&["src/**", "!src/keep/**"]).unwrap();
        assert!(!neg.prunes_dir("src"));
    }
}
