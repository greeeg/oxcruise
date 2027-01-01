//! The `path` of a `folders` entry, which `folder-structure`, `visibility` and
//! `circular-dependencies` share.
//!
//! A `path` is a list of globs for one folder. `{name}` captures one segment, and the other
//! options of the entry can use the capture. A glob matches only the folder it names, not the
//! folders below it, so `src/pages/{page}` does not match `src/pages/a/components`.

use oxcruise_config::Paths;

use crate::pattern::{Captures, PathPatterns, Role, placeholder_names};

#[derive(Debug)]
pub(crate) struct FolderPath {
    patterns: PathPatterns,
    /// The names that the positive globs capture.
    names: Vec<String>,
    /// When every positive glob matches only paths with a fixed number of `/` separators
    /// (no `**` and no brace alternations), holds that exact count.
    exact_slashes: Option<usize>,
}

/// Returns the fixed `/` count of a positive glob if it contains no `**`, escapes, character
/// classes, or brace alternations (only `{ident}` single-segment captures are allowed).
fn fixed_slash_count(glob: &str) -> Option<usize> {
    let s = glob.strip_prefix("./").unwrap_or(glob);
    if s.contains("**") {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut slashes = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' | b'[' => return None,
            b'/' => {
                slashes += 1;
                i += 1;
            }
            b'{' => {
                // Allow only `{ident}` single-segment capture placeholders; reject `{a,b}`.
                let rel_close = s[i + 1..].find('}')?;
                let inner = &s[i + 1..i + 1 + rel_close];
                let mut chars = inner.chars();
                let is_ident = chars
                    .next()
                    .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
                    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
                if !is_ident {
                    return None;
                }
                i += rel_close + 2;
            }
            _ => i += 1,
        }
    }
    Some(slashes)
}

impl FolderPath {
    /// `where_` names the entry in the error, for example `folders[2]`.
    pub(crate) fn new(path: &Paths, where_: &str) -> Result<Self, String> {
        let globs = path.to_vec();
        if globs.is_empty() || globs.iter().any(String::is_empty) {
            return Err(format!("{where_}: `path` needs a glob"));
        }
        let patterns = PathPatterns::exact(&globs, Role::Capturing)
            .map_err(|e| format!("{where_}: `path`: {e}"))?;
        let names = globs
            .iter()
            .filter(|g| !g.starts_with('!'))
            .flat_map(|g| placeholder_names(g.strip_prefix("./").unwrap_or(g)))
            .map(str::to_string)
            .collect();
        let mut exact_slashes: Option<usize> = None;
        let mut has_positive = false;
        let mut uniform = true;
        for g in globs.iter().filter(|g| !g.starts_with('!')) {
            has_positive = true;
            match (exact_slashes, fixed_slash_count(g)) {
                (None, Some(k)) => exact_slashes = Some(k),
                (Some(prev), Some(k)) if prev == k => {}
                _ => {
                    uniform = false;
                    break;
                }
            }
        }
        let exact_slashes = (has_positive && uniform).then_some(exact_slashes).flatten();
        Ok(Self {
            patterns,
            names,
            exact_slashes,
        })
    }

    /// Does every `{name}` in `globs` (the value of option `key`) name a capture of `path`? A
    /// reference to a capture that does not exist can never match, so it is a mistake in the
    /// config. All the errors, not the first.
    pub(crate) fn check_references(
        &self,
        globs: &[String],
        key: &str,
        where_: &str,
    ) -> Vec<String> {
        let mut errors = vec![];
        for glob in globs {
            for name in placeholder_names(glob.strip_prefix('!').unwrap_or(glob)) {
                if !self.names.iter().any(|n| n == name) {
                    errors.push(format!(
                        "{where_}: `{key}`: `{{{name}}}` in `{glob}` is not captured by `path`"
                    ));
                }
            }
        }
        errors
    }

    /// The text that every matching path starts with. A filter for the paths to try.
    pub(crate) fn prefix(&self) -> &str {
        self.patterns.literal_prefix()
    }

    /// Whether any positive glob defines a `{name}` capture.
    #[inline]
    pub(crate) fn has_captures(&self) -> bool {
        !self.names.is_empty()
    }

    /// Exact number of `/` separators in every matching path, when fixed across all positive globs.
    #[inline]
    pub(crate) fn exact_slashes(&self) -> Option<usize> {
        self.exact_slashes
    }

    /// The captures if `path` matches. The root folder is `.`.
    pub(crate) fn capture(&self, path: &str) -> Option<Captures> {
        self.patterns.capture(path)
    }

    /// Allocation-free match check when captured values are not needed.
    #[inline]
    pub(crate) fn is_match(&self, path: &str) -> bool {
        self.patterns.matches_capturing(path)
    }
}

/// `folder/name`, where the root folder is `""`.
pub(crate) fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_string()
    } else {
        format!("{folder}/{name}")
    }
}

/// The folder as a user reads it: the root folder is `.`.
pub(crate) fn label(folder: &str) -> &str {
    if folder.is_empty() { "." } else { folder }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxcruise_config::OneOrMany;

    fn path(globs: &[&str]) -> FolderPath {
        let many = OneOrMany::Many(globs.iter().map(std::string::ToString::to_string).collect());
        FolderPath::new(&many, "folders[0]").unwrap()
    }

    #[test]
    fn a_path_matches_the_folder_it_names_and_captures_segments() {
        let p = path(&["src/pages/{page}"]);
        assert_eq!(p.prefix(), "src/pages/");
        assert_eq!(p.capture("src/pages/home").unwrap()["page"], "home");
        assert!(p.capture("src/pages/home/components").is_none());
        assert!(p.capture("src/pages").is_none());
    }

    #[test]
    fn negations_narrow_the_path() {
        let p = path(&["src/pages/{page}", "!src/pages/legacy"]);
        assert!(p.capture("src/pages/home").is_some());
        assert!(p.capture("src/pages/legacy").is_none());
        assert_eq!(path(&["!legacy"]).prefix(), "");
    }

    #[test]
    fn the_prefix_is_common_to_all_globs() {
        assert_eq!(path(&["src/a/**", "src/b/{x}"]).prefix(), "src/");
        assert_eq!(path(&["**"]).prefix(), "");
        assert_eq!(path(&["packages/{p}"]).prefix(), "packages/");
    }

    #[test]
    fn an_empty_path_is_an_error() {
        let err = FolderPath::new(&OneOrMany::Many(vec![]), "folders[1]").unwrap_err();
        assert_eq!(err, "folders[1]: `path` needs a glob");
        let err = FolderPath::new(&OneOrMany::One(String::new()), "folders[2]").unwrap_err();
        assert_eq!(err, "folders[2]: `path` needs a glob");
    }

    #[test]
    fn references_must_be_captured_by_the_path() {
        let p = path(&["src/pages/{page}", "!src/pages/{legacy}"]);
        let globs = |g: &[&str]| {
            g.iter()
                .map(std::string::ToString::to_string)
                .collect::<Vec<_>>()
        };
        assert!(
            p.check_references(
                &globs(&["{page}.ts", "index.{ts,tsx}", "!{page}.old"]),
                "require",
                "folders[0]"
            )
            .is_empty()
        );
        // `legacy` is only in a negation, so it captures nothing
        let errors = p.check_references(
            &globs(&["{legacy}.ts", "{typo}/x"]),
            "require",
            "folders[0]",
        );
        assert_eq!(errors.len(), 2);
        assert_eq!(
            errors[1],
            "folders[0]: `require`: `{typo}` in `{typo}/x` is not captured by `path`"
        );
    }

    #[test]
    fn join_and_label() {
        assert_eq!(join("", "a.ts"), "a.ts");
        assert_eq!(join("src", "a.ts"), "src/a.ts");
        assert_eq!(label(""), ".");
        assert_eq!(label("src"), "src");
    }

    #[test]
    fn fixed_slash_count_disables_depth_filter_for_escapes_and_char_classes() {
        assert_eq!(fixed_slash_count("src/pages/{page}"), Some(2));
        assert_eq!(fixed_slash_count(r"src\/ui"), None);
        assert_eq!(fixed_slash_count("src/[a/]"), None);

        let escaped = path(&[r"src\/ui"]);
        assert_eq!(escaped.exact_slashes(), None);
        assert!(escaped.capture("src/ui").is_some());

        let class_pat = path(&["src/[a/]"]);
        assert_eq!(class_pat.exact_slashes(), None);
        assert!(class_pat.capture("src/a").is_some());
    }
}
