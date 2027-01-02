//! Path patterns for rules: globs with `!` negation and captures.
//!
//! * A glob may contain `{name}`, which captures one path segment on the
//!   `from` side and is substituted on the `to` side: `src/features/{f}/**`.
//! * A leading `!` negates a glob. A list matches a path when some positive glob
//!   matches and no negated glob does; a list of only negations means "everything
//!   except". Negated globs may refer to captures too.
//!
//! Everything compiles to the `regex` crate, so matching is linear-time.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use regex::{Regex, RegexSet};
use rustc_hash::FxHashMap;

pub(crate) type Captures = FxHashMap<String, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// Defines captures (`from` side).
    Capturing,
    /// Refers to captures (`to` side) and ordinary standalone patterns.
    Referencing,
}

#[derive(Debug)]
pub(crate) struct PathPatterns {
    positive: Vec<Item>,
    negative: Vec<Item>,
    /// Combined automaton when `positive` has 2+ non-capturing static regexes.
    /// Those regexes are omitted from `positive` to avoid compiling them twice.
    positive_set: Option<RegexSet>,
    /// Combined automaton when `negative` has 2+ static regexes.
    /// Those regexes are omitted from `negative` to avoid compiling them twice.
    negative_set: Option<RegexSet>,
    /// The text that every path matching a positive glob starts with.
    prefix: String,
}

#[derive(Debug)]
enum Item {
    Static(Regex),
    /// Plain literal path with no wildcards or captures: matched by direct byte comparison.
    PlainLiteral {
        text: String,
        exact: bool,
    },
    /// Exact glob containing a single `*` wildcard (e.g. `m*.ts`, `*.tsx`): matched by prefix +
    /// suffix + no `/` in the wildcard span, with zero regex engine overhead.
    SingleStarExact {
        prefix: String,
        suffix: String,
    },
    /// Exact glob with a single `{ident}` capture and no other wildcards (e.g. `src/features/{f}`):
    /// matched by prefix + suffix + non-empty `/`-free capture span, avoiding regex compilation.
    SingleCaptureExact {
        prefix: String,
        suffix: String,
        name: String,
    },
    /// Literal prefix followed by `/**` (e.g. `src/**`): matches any path starting with `prefix/`.
    GlobstarPrefix {
        /// Includes trailing `/`, e.g. `"src/"`.
        prefix_slash: String,
    },
    Template(Template),
    /// Text and references only, so it names one path once the captures are known: compared as
    /// text, with no regex to compile per capture.
    Literal {
        literal: Literal,
        exact: bool,
    },
    /// `{prefix}/{cap}/**` (literal prefix + `/**`): matches descendants via pure byte-slice
    /// prefix comparison with zero regex compilation or locks.
    GlobstarLiteral {
        literal: Literal,
    },
}

static NEXT_TEMPLATE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
struct Template {
    id: u64,
    source: String,
    exact: bool,
}

enum CompiledPart<'a> {
    Ready(Item),
    /// Non-capturing static regex source, deferred so 2+ of them compile straight into a
    /// `RegexSet` without first compiling each individual `Regex`.
    StaticRegex(&'a str, String),
}

impl Item {
    fn prepare<'a>(
        glob: &'a str,
        capturing: bool,
        exact: bool,
    ) -> Result<CompiledPart<'a>, String> {
        let src = glob.strip_prefix("./").unwrap_or(glob);
        if !capturing && placeholder_spans(src).next().is_some() {
            let lit_src = if !exact && src.len() > 1 {
                src.trim_end_matches('/')
            } else {
                src
            };
            if let Some(literal) = Literal::parse(lit_src) {
                return Ok(CompiledPart::Ready(Self::Literal { literal, exact }));
            }
            if let Some(prefix) = src.strip_suffix("/**")
                && !prefix.is_empty()
                && let Some(literal) = Literal::parse(prefix)
            {
                return Ok(CompiledPart::Ready(Self::GlobstarLiteral { literal }));
            }
            return Ok(CompiledPart::Ready(Self::Template(Template {
                id: NEXT_TEMPLATE_ID.fetch_add(1, Ordering::Relaxed),
                source: src.to_string(),
                exact,
            })));
        }
        if capturing && exact && !src.contains(['*', '?', '[', ']', '\\']) {
            let mut spans = placeholder_spans(src);
            if let Some((start, end, name)) = spans.next()
                && spans.next().is_none()
            {
                let pre = &src[..start];
                let suf = &src[end..];
                if !pre.contains(['{', '}']) && !suf.contains(['{', '}']) {
                    return Ok(CompiledPart::Ready(Self::SingleCaptureExact {
                        prefix: pre.to_string(),
                        suffix: suf.to_string(),
                        name: name.to_string(),
                    }));
                }
            }
        }
        if !capturing && !src.is_empty() {
            if !src.contains(['*', '?', '[', ']', '{', '}', '\\']) {
                let text = if !exact && src.len() > 1 {
                    src.trim_end_matches('/')
                } else {
                    src
                };
                return Ok(CompiledPart::Ready(Self::PlainLiteral {
                    text: text.to_string(),
                    exact,
                }));
            }
            if let Some(pre) = src.strip_suffix("/**")
                && !pre.is_empty()
                && !pre.contains(['*', '?', '[', ']', '{', '}', '\\'])
            {
                return Ok(CompiledPart::Ready(Self::GlobstarPrefix {
                    prefix_slash: format!("{pre}/"),
                }));
            }
            if exact
                && !src.contains(['?', '[', ']', '{', '}', '\\'])
                && let Some((pre, suf)) = src.split_once('*')
                && !suf.contains('*')
            {
                return Ok(CompiledPart::Ready(Self::SingleStarExact {
                    prefix: pre.to_string(),
                    suffix: suf.to_string(),
                }));
            }
        }
        if capturing
            && !src.is_empty()
            && placeholder_spans(src).next().is_none()
            && let Some(pre) = src.strip_suffix("/**")
            && !pre.is_empty()
            && !pre.contains(['*', '?', '[', ']', '{', '}', '\\'])
        {
            return Ok(CompiledPart::Ready(Self::GlobstarPrefix {
                prefix_slash: format!("{pre}/"),
            }));
        }
        let re_src = glob_regex(src, capturing, exact);
        if !capturing || placeholder_spans(src).next().is_none() {
            return Ok(CompiledPart::StaticRegex(glob, re_src));
        }
        Regex::new(&re_src)
            .map(|re| CompiledPart::Ready(Self::Static(re)))
            .map_err(|e| format!("invalid pattern `{glob}`: {e}"))
    }

    #[inline]
    fn is_match(&self, path: &str, caps: &Captures) -> bool {
        match self {
            Self::Static(re) => re.is_match(path),
            Self::PlainLiteral { text, exact } => {
                if *exact {
                    path == text.as_str()
                } else {
                    path == text.as_str()
                        || path
                            .strip_prefix(text.as_str())
                            .is_some_and(|r| r.starts_with('/'))
                }
            }
            Self::SingleStarExact { prefix, suffix } => {
                path.len() >= prefix.len() + suffix.len()
                    && path.starts_with(prefix.as_str())
                    && path.ends_with(suffix.as_str())
                    && !path[prefix.len()..path.len() - suffix.len()].contains('/')
            }
            Self::SingleCaptureExact { prefix, suffix, .. } => {
                path.len() > prefix.len() + suffix.len()
                    && path.starts_with(prefix.as_str())
                    && path.ends_with(suffix.as_str())
                    && !path[prefix.len()..path.len() - suffix.len()].contains('/')
            }
            Self::GlobstarPrefix { prefix_slash } => path.starts_with(prefix_slash.as_str()),
            Self::Template(t) => t.regex(caps).is_some_and(|re| re.is_match(path)),
            Self::Literal { literal, exact } => literal.names(path, caps, *exact),
            Self::GlobstarLiteral { literal } => literal.names_descendant(path, caps),
        }
    }
}

fn finalize_parts(parts: Vec<CompiledPart<'_>>) -> Result<(Vec<Item>, Option<RegexSet>), String> {
    let mut static_count = 0usize;
    let mut any_capturing = false;
    for part in &parts {
        match part {
            CompiledPart::StaticRegex(..) => static_count += 1,
            CompiledPart::Ready(Item::Static(re)) if re.captures_len() > 1 => {
                any_capturing = true;
            }
            CompiledPart::Ready(Item::SingleCaptureExact { .. }) => {
                any_capturing = true;
            }
            CompiledPart::Ready(_) => {}
        }
    }
    if !any_capturing && static_count >= 2 {
        let mut items = Vec::with_capacity(parts.len() - static_count);
        let mut static_srcs: Vec<(&str, String)> = Vec::with_capacity(static_count);
        for part in parts {
            match part {
                CompiledPart::Ready(item) => items.push(item),
                CompiledPart::StaticRegex(glob, src) => static_srcs.push((glob, src)),
            }
        }
        if let Ok(set) = RegexSet::new(static_srcs.iter().map(|(_, s)| s.as_str())) {
            return Ok((items, Some(set)));
        }
        for (glob, src) in static_srcs {
            let re = Regex::new(&src).map_err(|e| format!("invalid pattern `{glob}`: {e}"))?;
            items.push(Item::Static(re));
        }
        return Ok((items, None));
    }
    // Preserve original glob order when capturing patterns are present or no `RegexSet` is built.
    let mut items = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            CompiledPart::Ready(item) => items.push(item),
            CompiledPart::StaticRegex(glob, src) => {
                let re = Regex::new(&src).map_err(|e| format!("invalid pattern `{glob}`: {e}"))?;
                items.push(Item::Static(re));
            }
        }
    }
    Ok((items, None))
}

impl PathPatterns {
    pub(crate) fn new(globs: &[String], role: Role) -> Result<Self, String> {
        Self::build(globs, role, false)
    }

    /// Like [`PathPatterns::new`], but a glob matches only the paths it names. `src/pages` then
    /// does not match `src/pages/a`, as it does elsewhere. For rules that match one folder or file
    /// at a time.
    pub(crate) fn exact(globs: &[String], role: Role) -> Result<Self, String> {
        Self::build(globs, role, true)
    }

    fn build(globs: &[String], role: Role, exact: bool) -> Result<Self, String> {
        let mut pos_parts = Vec::new();
        let mut neg_parts = Vec::new();
        let mut prefix: Option<&str> = None;
        let capturing = role == Role::Capturing;
        for g in globs {
            match g.strip_prefix('!') {
                Some(neg) => neg_parts.push(Item::prepare(neg, false, exact)?),
                None => {
                    pos_parts.push(Item::prepare(g, capturing, exact)?);
                    let mut stripped = g.strip_prefix("./").unwrap_or(g);
                    if !exact && stripped.len() > 1 {
                        stripped = stripped.trim_end_matches('/');
                    }
                    let literal = literal_prefix(stripped);
                    prefix = Some(match prefix {
                        Some(p) => common_prefix(p, literal),
                        None => literal,
                    });
                }
            }
        }
        let (positive, positive_set) = finalize_parts(pos_parts)?;
        let (negative, negative_set) = finalize_parts(neg_parts)?;
        Ok(Self {
            positive,
            negative,
            positive_set,
            negative_set,
            prefix: prefix.unwrap_or_default().to_string(),
        })
    }

    pub(crate) fn empty() -> Self {
        Self {
            positive: vec![],
            negative: vec![],
            positive_set: None,
            negative_set: None,
            prefix: String::new(),
        }
    }

    /// The text that every path this list matches starts with: the part of its globs before the
    /// first wildcard or capture. Empty if there is none, or if the list only negates. A cheap
    /// filter for the paths to try.
    pub(crate) fn literal_prefix(&self) -> &str {
        &self.prefix
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.positive.is_empty()
            && self.positive_set.is_none()
            && self.negative.is_empty()
            && self.negative_set.is_none()
    }

    /// Does some glob refer to a capture? If not, a match depends on the path alone.
    pub(crate) fn refers_to_captures(&self) -> bool {
        self.positive.iter().chain(&self.negative).any(|i| {
            matches!(
                i,
                Item::Template(_) | Item::Literal { .. } | Item::GlobstarLiteral { .. }
            )
        })
    }

    /// Fast check whether `path` can possibly match `self.prefix`.
    /// A glob like `src/**` has `prefix = "src/"` yet also matches `"src"` itself.
    fn matches_prefix(&self, path: &str) -> bool {
        self.prefix.is_empty()
            || path.starts_with(&self.prefix)
            || self.prefix.strip_suffix('/').is_some_and(|dir| path == dir)
    }

    /// Does the list match `path`? Patterns that refer to captures that `caps` lacks never
    /// match, so a negated one then excludes nothing. An empty list matches nothing.
    pub(crate) fn is_match(&self, path: &str, caps: &Captures) -> bool {
        if self.is_empty() || !self.matches_prefix(path) {
            return false;
        }
        let included = if self.positive.is_empty() && self.positive_set.is_none() {
            true
        } else {
            self.positive.iter().any(|i| i.is_match(path, caps))
                || self
                    .positive_set
                    .as_ref()
                    .is_some_and(|set| set.is_match(path))
        };
        if !included {
            return false;
        }
        if self.negative.iter().any(|i| i.is_match(path, caps))
            || self
                .negative_set
                .as_ref()
                .is_some_and(|set| set.is_match(path))
        {
            return false;
        }
        true
    }

    /// Captures of the first matching positive glob, or `None` if the list does not match.
    /// An empty list matches everything with no captures.
    pub(crate) fn capture(&self, path: &str) -> Option<Captures> {
        if self.is_empty() {
            return Some(Captures::default());
        }
        if !self.matches_prefix(path) {
            return None;
        }
        let mut caps = Captures::default();
        if !self.positive.is_empty() || self.positive_set.is_some() {
            let found = self.positive.iter().find_map(|i| match i {
                // no groups: nothing to extract, and `is_match` is cheaper than `captures`
                Item::Static(re) if re.captures_len() == 1 => {
                    re.is_match(path).then(Captures::default)
                }
                Item::Static(re) => re.captures(path).map(|c| {
                    let mut caps = Captures::default();
                    for (idx, name) in re.capture_names().enumerate().skip(1) {
                        if let (Some(m), Some(n)) = (c.get(idx), name) {
                            caps.insert(n.to_string(), m.as_str().to_string());
                        }
                    }
                    caps
                }),
                Item::SingleCaptureExact {
                    prefix,
                    suffix,
                    name,
                } => {
                    if path.len() > prefix.len() + suffix.len()
                        && path.starts_with(prefix.as_str())
                        && path.ends_with(suffix.as_str())
                    {
                        let mid = &path[prefix.len()..path.len() - suffix.len()];
                        if !mid.contains('/') {
                            let mut caps = Captures::default();
                            caps.insert(name.clone(), mid.to_string());
                            return Some(caps);
                        }
                    }
                    None
                }
                Item::PlainLiteral { .. }
                | Item::SingleStarExact { .. }
                | Item::GlobstarPrefix { .. } => i
                    .is_match(path, &Captures::default())
                    .then(Captures::default),
                Item::Template(_) | Item::Literal { .. } | Item::GlobstarLiteral { .. } => None,
            });
            caps = match found {
                Some(c) => c,
                None if self
                    .positive_set
                    .as_ref()
                    .is_some_and(|set| set.is_match(path)) =>
                {
                    Captures::default()
                }
                None => return None,
            };
        }
        let excluded = self.negative.iter().any(|i| i.is_match(path, &caps))
            || self
                .negative_set
                .as_ref()
                .is_some_and(|set| set.is_match(path));
        (!excluded).then_some(caps)
    }

    /// Allocation-free match check for a capturing pattern when the caller does not need the
    /// captured values (falls back to `capture` only when a negated pattern references a capture).
    pub(crate) fn matches_capturing(&self, path: &str) -> bool {
        if self.is_empty() {
            return true;
        }
        if !self.matches_prefix(path) {
            return false;
        }
        let neg_uses_caps = self.negative.iter().any(|i| {
            matches!(
                i,
                Item::Template(_) | Item::Literal { .. } | Item::GlobstarLiteral { .. }
            )
        });
        if neg_uses_caps {
            return self.capture(path).is_some();
        }
        let none = Captures::default();
        let included = if self.positive.is_empty() && self.positive_set.is_none() {
            true
        } else {
            self.positive.iter().any(|i| i.is_match(path, &none))
                || self
                    .positive_set
                    .as_ref()
                    .is_some_and(|set| set.is_match(path))
        };
        if !included {
            return false;
        }
        !(self.negative.iter().any(|i| i.is_match(path, &none))
            || self
                .negative_set
                .as_ref()
                .is_some_and(|set| set.is_match(path)))
    }
}

impl Template {
    /// Lock-free thread-local cache keyed by `(template_id, captured_values)` so rayon workers
    /// never contend on a shared `RwLock`.
    fn regex(&self, caps: &Captures) -> Option<Arc<Regex>> {
        type TemplateCache = (usize, FxHashMap<u64, FxHashMap<String, Option<Arc<Regex>>>>);
        thread_local! {
            static KEY: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
            static LOCAL_CACHE: std::cell::RefCell<TemplateCache> =
                std::cell::RefCell::new((0, FxHashMap::default()));
        }
        const CACHE_LIMIT: usize = 4096;
        KEY.with_borrow_mut(|key| {
            key.clear();
            if !cache_key(&self.source, caps, key) {
                return None;
            }
            LOCAL_CACHE.with_borrow_mut(|cache| {
                if let Some(hit) = cache.1.get(&self.id).and_then(|m| m.get(key.as_str())) {
                    return hit.clone();
                }
                let (substituted, _) = substitute(&self.source, caps)?;
                let compiled = Regex::new(&glob_regex(&substituted, false, self.exact))
                    .ok()
                    .map(Arc::new);
                if cache.0 >= CACHE_LIMIT {
                    cache.1.clear();
                    cache.0 = 0;
                }
                cache.0 += 1;
                cache
                    .1
                    .entry(self.id)
                    .or_default()
                    .insert(key.clone(), compiled.clone());
                compiled
            })
        })
    }
}

/// `(start, end, name)` of each unescaped `{ident}` placeholder.
fn placeholder_spans(src: &str) -> impl Iterator<Item = (usize, usize, &str)> {
    let bytes = src.as_bytes();
    let mut idx = 0;
    std::iter::from_fn(move || {
        while let Some(rel) = src[idx..].find('{') {
            let start = idx + rel;
            let backslashes = bytes[..start]
                .iter()
                .rev()
                .take_while(|&&b| b == b'\\')
                .count();
            if backslashes % 2 == 1 {
                idx = start + 1;
                continue;
            }
            if let Some(close) = src[start..].find('}') {
                let name = &src[start + 1..start + close];
                idx = start + close + 1;
                if is_ident(name) {
                    return Some((start, idx, name));
                }
            } else {
                break;
            }
        }
        None
    })
}

/// The names of the `{name}` references in `glob`.
pub(crate) fn placeholder_names(glob: &str) -> impl Iterator<Item = &str> {
    placeholder_spans(glob).map(|(_, _, name)| name)
}

fn is_ident(s: &str) -> bool {
    let mut c = s.chars();
    c.next()
        .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
        && c.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Write the cache key of a template under `caps` into `key`: the captured values it refers to.
/// `false` when a placeholder has no capture.
fn cache_key(src: &str, caps: &Captures, key: &mut String) -> bool {
    for (_, _, name) in placeholder_spans(src) {
        let Some(v) = caps.get(name) else {
            return false;
        };
        key.push_str(v);
        key.push('\0');
    }
    true
}

/// Replace references with captured text. Returns the new source and a cache key.
fn substitute(src: &str, caps: &Captures) -> Option<(String, String)> {
    let mut out = String::new();
    let mut key = String::new();
    let mut last = 0;
    for (s, e, name) in placeholder_spans(src) {
        out.push_str(&src[last..s]);
        let v = caps.get(name)?;
        // glob metacharacters in captured text are inert after glob_to_regex only if escaped
        out.push_str(&escape_glob(v));
        key.push_str(v);
        key.push('\0');
        last = e;
    }
    out.push_str(&src[last..]);
    Some((out, key))
}

fn escape_glob(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The text of `glob` before its first wildcard, `{` or escape.
fn literal_prefix(glob: &str) -> &str {
    &glob[..glob.find(['*', '?', '[', '{', '\\']).unwrap_or(glob.len())]
}

fn common_prefix<'a>(a: &'a str, b: &str) -> &'a str {
    let len = a
        .char_indices()
        .zip(b.chars())
        .take_while(|((_, x), y)| x == y)
        .last()
        .map_or(0, |((i, c), _)| i + c.len_utf8());
    &a[..len]
}

/// A glob that is text and `{name}` references only, such as `{c}.test.tsx`. Once the captures
/// are known it names one path, so it needs no regex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Literal {
    parts: Vec<LiteralPart>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LiteralPart {
    Text(String),
    Capture(String),
}

impl Literal {
    /// `None` if `glob` has a wildcard, an alternation or an escape.
    pub(crate) fn parse(glob: &str) -> Option<Self> {
        let src = glob.strip_prefix("./").unwrap_or(glob);
        let mut parts = vec![];
        let mut last = 0;
        for (start, end, name) in placeholder_spans(src) {
            parts.push(LiteralPart::Text(src[last..start].to_string()));
            parts.push(LiteralPart::Capture(name.to_string()));
            last = end;
        }
        parts.push(LiteralPart::Text(src[last..].to_string()));
        let plain = parts.iter().all(|p| match p {
            LiteralPart::Text(t) => !t.contains(['*', '?', '[', ']', '{', '}', '\\']),
            LiteralPart::Capture(_) => true,
        });
        plain.then_some(Self { parts })
    }

    /// Does `path` equal this glob under `caps`? Unless `exact`, a path below it matches too, as
    /// for any glob. `false` if `caps` lacks a reference. Allocates nothing.
    fn names(&self, path: &str, caps: &Captures, exact: bool) -> bool {
        let mut rest = path;
        for p in &self.parts {
            let text = match p {
                LiteralPart::Text(t) => t.as_str(),
                LiteralPart::Capture(name) => match caps.get(name) {
                    Some(v) => v.as_str(),
                    None => return false,
                },
            };
            match rest.strip_prefix(text) {
                Some(r) => rest = r,
                None => return false,
            }
        }
        rest.is_empty() || (!exact && rest.starts_with('/'))
    }

    /// Does `path` match `<literal>/**` (strictly beneath the directory)? Allocates nothing.
    fn names_descendant(&self, path: &str, caps: &Captures) -> bool {
        let mut rest = path;
        for p in &self.parts {
            let text = match p {
                LiteralPart::Text(t) => t.as_str(),
                LiteralPart::Capture(name) => match caps.get(name) {
                    Some(v) => v.as_str(),
                    None => return false,
                },
            };
            match rest.strip_prefix(text) {
                Some(r) => rest = r,
                None => return false,
            }
        }
        rest.starts_with('/')
    }

    /// The path, with each reference replaced by its capture. `None` if `caps` lacks one.
    pub(crate) fn resolve(&self, caps: &Captures) -> Option<String> {
        let mut out = String::new();
        for p in &self.parts {
            match p {
                LiteralPart::Text(t) => out.push_str(t),
                LiteralPart::Capture(name) => out.push_str(caps.get(name)?),
            }
        }
        Some(out)
    }
}

/// `src`, with each `{name}` that `caps` has replaced by its value and escaped `\{` unescaped.
/// For messages.
pub(crate) fn fill_captures(src: &str, caps: &Captures) -> String {
    let mut out = String::with_capacity(src.len());
    let mut last = 0;
    for (start, end, name) in placeholder_spans(src) {
        push_unescaped_braces(&mut out, &src[last..start]);
        match caps.get(name) {
            Some(v) => out.push_str(v),
            None => out.push_str(&src[start..end]),
        }
        last = end;
    }
    push_unescaped_braces(&mut out, &src[last..]);
    out
}

/// Append `segment` to `out`, removing one escaping backslash before `{` when preceded by an odd
/// run of backslashes (matching `placeholder_spans`).
fn push_unescaped_braces(out: &mut String, segment: &str) {
    if !segment.contains("\\{") {
        out.push_str(segment);
        return;
    }
    let bytes = segment.as_bytes();
    let mut last = 0;
    let mut idx = 0;
    while let Some(rel) = segment[idx..].find('{') {
        let pos = idx + rel;
        let backslashes = bytes[..pos]
            .iter()
            .rev()
            .take_while(|&&b| b == b'\\')
            .count();
        if backslashes % 2 == 1 {
            out.push_str(&segment[last..pos - 1]);
            out.push('{');
            last = pos + 1;
        }
        idx = pos + 1;
    }
    out.push_str(&segment[last..]);
}

/// Translate a glob to an anchored regex; `exact` makes a glob match only the paths it names.
fn glob_regex(glob: &str, capturing: bool, exact: bool) -> String {
    use std::fmt::Write as _;
    let glob = if !exact && glob.len() > 1 {
        glob.trim_end_matches('/')
    } else {
        glob
    };
    let chars: Vec<char> = glob.chars().collect();
    let mut out = String::from("^");
    let mut i = 0;
    let mut ends_with_globstar_dir = false;
    let mut ends_with_wildcard = false;
    while i < chars.len() {
        let c = chars[i];
        ends_with_globstar_dir = false;
        ends_with_wildcard = false;
        match c {
            '*' if chars.get(i + 1) == Some(&'*') => {
                let at_seg_start = i == 0 || chars[i - 1] == '/';
                let followed_by_slash = chars.get(i + 2) == Some(&'/');
                if at_seg_start && followed_by_slash {
                    out.push_str("(?:.*/)?");
                    i += 3;
                    continue;
                }
                if i > 0 && chars[i - 1] == '/' && i + 2 == chars.len() {
                    out.push_str(".*");
                    ends_with_globstar_dir = true;
                } else {
                    out.push_str(".*");
                    ends_with_wildcard = true;
                }
                i += 2;
                continue;
            }
            '*' => {
                out.push_str("[^/]*");
                ends_with_wildcard = true;
            }
            '?' => {
                out.push_str("[^/]");
                ends_with_wildcard = true;
            }
            '[' => {
                if let Some(close) = chars[i..].iter().position(|&c| c == ']') {
                    let class: String = chars[i..=i + close].iter().collect();
                    out.push_str(&class.replacen("[!", "[^/", 1));
                    i += close + 1;
                    continue;
                }
                out.push_str("\\[");
            }
            '{' => {
                if let Some(close) = chars[i..].iter().position(|&c| c == '}') {
                    let inner: String = chars[i + 1..i + close].iter().collect();
                    if capturing && is_ident(&inner) {
                        let _ = write!(out, "(?P<{inner}>[^/]+)");
                    } else {
                        let alts: Vec<String> = inner
                            .split(',')
                            .map(|a| {
                                let re = glob_regex(a, false, true);
                                re.strip_prefix('^')
                                    .unwrap_or(&re)
                                    .strip_suffix('$')
                                    .unwrap_or(&re)
                                    .to_string()
                            })
                            .collect();
                        let _ = write!(out, "(?:{})", alts.join("|"));
                    }
                    i += close + 1;
                    continue;
                }
                out.push_str("\\{");
            }
            '\\' if i + 1 < chars.len() => {
                out.push_str(&regex::escape(&chars[i + 1].to_string()));
                i += 2;
                continue;
            }
            c => out.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    if !ends_with_globstar_dir && !ends_with_wildcard && !exact {
        out.push_str("(?:/.*)?");
    }
    out.push('$');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pats(globs: &[&str], role: Role) -> PathPatterns {
        let globs: Vec<String> = globs.iter().map(std::string::ToString::to_string).collect();
        PathPatterns::new(&globs, role).unwrap()
    }
    fn none() -> Captures {
        Captures::default()
    }

    /// `tests/fixtures/glob-cases.json` is also run by the JS `matchesGlob` (apps/oxcruise).
    #[test]
    fn shared_glob_table() {
        let table: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/glob-cases.json")).unwrap();
        for case in table["cases"].as_array().unwrap() {
            let (glob, path, want) = (
                case[0].as_str().unwrap(),
                case[1].as_str().unwrap(),
                case[2].as_bool().unwrap(),
            );
            let p = pats(&[glob], Role::Referencing);
            assert_eq!(
                p.is_match(path, &none()),
                want,
                "PathPatterns: {glob} vs {path}"
            );
            let m = oxcruise_graph::PathMatcher::new(&[glob]).unwrap();
            assert_eq!(m.is_match(path), want, "PathMatcher: {glob} vs {path}");
        }
    }

    #[test]
    fn glob_semantics() {
        let p = pats(
            &["src/*.ts", "lib", "**/*.test.ts", "a/**/z.ts", "x/**"],
            Role::Referencing,
        );
        for yes in [
            "src/a.ts",
            "lib",
            "lib/deep/a.ts",
            "a.test.ts",
            "d/e/a.test.ts",
            "a/z.ts",
            "a/b/c/z.ts",
            "x/y/z",
        ] {
            assert!(p.is_match(yes, &none()), "{yes} should match");
        }
        for no in [
            "src/deep/a.ts",
            "library/a.ts",
            "a/b/y.ts",
            "x",
            "xx/y",
            "src/a.tsx",
        ] {
            assert!(!p.is_match(no, &none()), "{no} should not match");
        }
    }

    #[test]
    fn braces_and_classes() {
        let p = pats(&["src/*.{ts,tsx}", "[ab]/f.js"], Role::Referencing);
        assert!(p.is_match("src/a.ts", &none()) && p.is_match("src/a.tsx", &none()));
        assert!(!p.is_match("src/a.js", &none()));
        assert!(p.is_match("a/f.js", &none()) && !p.is_match("c/f.js", &none()));
    }

    #[test]
    fn named_captures_in_globs() {
        let from = pats(&["src/features/{feature}/**"], Role::Capturing);
        let caps = from.capture("src/features/billing/ui/x.ts").unwrap();
        assert_eq!(caps["feature"], "billing");
        assert!(from.capture("src/other/x.ts").is_none());

        let to = pats(&["src/features/{feature}/**"], Role::Referencing);
        assert!(to.is_match("src/features/billing/api.ts", &caps));
        assert!(!to.is_match("src/features/auth/api.ts", &caps));
        // a placeholder without a capture never matches
        assert!(!to.is_match("src/features/billing/api.ts", &none()));
    }

    #[test]
    fn negation_excludes_from_the_positive_globs() {
        let p = pats(
            &["src/**", "!src/generated/**", "!**/*.d.ts"],
            Role::Referencing,
        );
        assert!(p.is_match("src/a.ts", &none()));
        assert!(!p.is_match("src/generated/a.ts", &none()));
        assert!(!p.is_match("src/types.d.ts", &none()));
        assert!(!p.is_match("lib/a.ts", &none()));
    }

    #[test]
    fn only_negations_mean_everything_except() {
        let p = pats(&["!**/*.spec.ts", "!dist/**"], Role::Referencing);
        assert!(p.is_match("src/a.ts", &none()));
        assert!(!p.is_match("src/a.spec.ts", &none()));
        assert!(!p.is_match("dist/a.js", &none()));
        // from side: matches without captures, still honours the negations
        let from = pats(&["!**/*.spec.ts"], Role::Capturing);
        assert!(from.capture("src/a.ts").unwrap().is_empty());
        assert!(from.capture("src/a.spec.ts").is_none());
    }

    #[test]
    fn negated_globs_refer_to_captures() {
        let from = pats(&["src/features/{feature}/**"], Role::Capturing);
        let caps = from.capture("src/features/billing/x.ts").unwrap();
        let to = pats(
            &["src/features/**", "!src/features/{feature}/**"],
            Role::Referencing,
        );
        assert!(to.is_match("src/features/auth/api.ts", &caps));
        assert!(!to.is_match("src/features/billing/api.ts", &caps));
    }

    #[test]
    fn negations_on_the_from_side_see_its_captures() {
        let from = pats(
            &["src/features/{f}/**", "!src/features/{f}/shared/**"],
            Role::Capturing,
        );
        assert_eq!(from.capture("src/features/a/x.ts").unwrap()["f"], "a");
        assert!(from.capture("src/features/a/shared/x.ts").is_none());
    }

    #[test]
    fn captured_text_is_escaped() {
        let from = pats(&["pkg/{name}/**"], Role::Capturing);
        let caps = from.capture("pkg/a.b/x.ts").unwrap();
        let to = pats(&["pkg/{name}/**"], Role::Referencing);
        assert!(to.is_match("pkg/a.b/y.ts", &caps));
        assert!(!to.is_match("pkg/aXb/y.ts", &caps));
    }

    #[test]
    fn empty_matches_everything_for_capture() {
        assert!(PathPatterns::empty().capture("anything").is_some());
        assert!(!PathPatterns::empty().is_match("anything", &none()));
    }

    fn exact(globs: &[&str], role: Role) -> PathPatterns {
        let globs: Vec<String> = globs.iter().map(std::string::ToString::to_string).collect();
        PathPatterns::exact(&globs, role).unwrap()
    }

    #[test]
    fn exact_globs_match_only_what_they_name() {
        let p = exact(&["src/pages"], Role::Referencing);
        assert!(p.is_match("src/pages", &none()));
        assert!(!p.is_match("src/pages/a", &none()));
        // the ordinary form also matches below the folder
        assert!(pats(&["src/pages"], Role::Referencing).is_match("src/pages/a", &none()));
        // `**` still reaches below, because the glob says so (and `/**` requires `/`)
        let deep = exact(&["src/**"], Role::Referencing);
        assert!(!deep.is_match("src", &none()) && deep.is_match("src/a/b.ts", &none()));
        // captures and templates are exact too
        let c = exact(&["src/{f}"], Role::Capturing);
        assert_eq!(c.capture("src/a").unwrap()["f"], "a");
        assert!(c.capture("src/a/b").is_none());
        let t = exact(&["{f}.test.ts"], Role::Referencing);
        let caps: Captures = [("f".to_string(), "a".to_string())].into_iter().collect();
        assert!(t.is_match("a.test.ts", &caps) && !t.is_match("a.test.ts/x", &caps));
    }

    #[test]
    fn the_literal_prefix_is_the_text_before_the_first_wildcard() {
        let prefix = |globs: &[&str]| exact(globs, Role::Capturing).literal_prefix().to_string();
        assert_eq!(prefix(&["src/pages/{p}"]), "src/pages/");
        assert_eq!(prefix(&["src/**/x.ts"]), "src/");
        assert_eq!(prefix(&["src/a/*.ts", "src/b/*.ts"]), "src/");
        assert_eq!(prefix(&["src/a", "lib/b"]), "");
        assert_eq!(prefix(&["!src/a"]), "");
        assert_eq!(prefix(&["src/a", "!src/b"]), "src/a");
        assert_eq!(prefix(&["ü/{x}", "ü/y"]), "ü/");
    }

    #[test]
    fn a_template_of_text_and_references_is_compared_as_text_and_matches_like_its_regex() {
        let caps: Captures = [("f".to_string(), "a.b".to_string())].into_iter().collect();
        for exact in [false, true] {
            let globs = ["{f}.test.ts".to_string(), "src/{f}".to_string()];
            let p = if exact {
                PathPatterns::exact(&globs, Role::Referencing)
            } else {
                PathPatterns::new(&globs, Role::Referencing)
            }
            .unwrap();
            assert!(p.refers_to_captures());
            for (glob, path) in [
                ("a\\.b.test.ts", "a.b.test.ts"),
                ("a\\.b.test.ts", "aXb.test.ts"),
                ("a\\.b.test.ts", "a.b.test.ts/x"),
                ("a\\.b.test.ts", "a.b.test.tsx"),
                ("src/a\\.b", "src/a.b"),
                ("src/a\\.b", "src/a.b/deep/x.ts"),
                ("src/a\\.b", "src/a.bc"),
                ("src/a\\.b", "src"),
            ] {
                // the regex of the glob with the capture put in, as a template would compile it
                let re = regex::Regex::new(&glob_regex(glob, false, exact)).unwrap();
                assert_eq!(
                    p.is_match(path, &caps),
                    re.is_match(path),
                    "{glob} {path} {exact}"
                );
            }
            // no capture, no match
            assert!(!p.is_match("a.b.test.ts", &Captures::default()));
        }
    }

    #[test]
    fn literals_name_one_path_once_the_captures_are_known() {
        let caps: Captures = [("c".to_string(), "Button".to_string())]
            .into_iter()
            .collect();
        let lit = Literal::parse("{c}.test.tsx").unwrap();
        assert_eq!(lit.resolve(&caps).unwrap(), "Button.test.tsx");
        assert_eq!(lit.resolve(&Captures::default()), None);
        assert_eq!(
            Literal::parse("api/index.ts")
                .unwrap()
                .resolve(&caps)
                .unwrap(),
            "api/index.ts"
        );
        for glob in ["*.ts", "index.{ts,tsx}", "a?.ts", "[ab].ts", "a\\*.ts"] {
            assert!(Literal::parse(glob).is_none(), "{glob}");
        }
        assert_eq!(fill_captures("{c}.{ts,tsx}", &caps), "Button.{ts,tsx}");
        assert_eq!(fill_captures("{d}.ts", &caps), "{d}.ts");
        assert_eq!(
            fill_captures("Use import \\{api} from '{c}'", &caps),
            "Use import {api} from 'Button'"
        );
        assert_eq!(
            fill_captures("Use \\{api}", &Captures::default()),
            "Use {api}"
        );
    }

    #[test]
    fn mixed_literals_single_star_and_regex_set_match_regex_semantics() {
        let p = exact(
            &["m000.ts", "m*.ts", "**/*.spec.{ts,tsx}", "src/**/index.*"],
            Role::Referencing,
        );
        assert!(p.positive_set.is_some());
        for (path, want) in [
            ("m000.ts", true),
            ("m123.ts", true),
            ("a/m123.ts", false),
            ("a/b.spec.tsx", true),
            ("src/a/index.ts", true),
            ("src/a/other.ts", false),
        ] {
            assert_eq!(p.is_match(path, &none()), want, "exact path={path}");
        }

        // Capturing pattern listed after a non-capturing wildcard keeps first-match precedence.
        let cap = exact(&["src/**", "src/{f}/index.ts"], Role::Capturing);
        assert_eq!(cap.capture("src/auth/index.ts"), Some(Captures::default()));
        let cap2 = exact(&["src/{f}/index.ts", "src/**"], Role::Capturing);
        assert_eq!(cap2.capture("src/auth/index.ts").unwrap()["f"], "auth");

        // `SingleCaptureExact` after two static regexes must keep first-match precedence and not
        // reorder the static regexes into `positive_set`.
        let cap_order = exact(
            &["src/*", "other/*", "src/{f}", "!src/{f}"],
            Role::Capturing,
        );
        assert!(cap_order.positive_set.is_none());
        assert_eq!(cap_order.capture("src/auth"), Some(Captures::default()));

        // `GlobstarLiteral` must report `refers_to_captures() == true`.
        let cap_globstar = pats(&["src/features/{f}/**"], Role::Referencing);
        assert!(cap_globstar.refers_to_captures());
        let neg_globstar = pats(
            &["src/features/**", "!src/features/{f}/**"],
            Role::Referencing,
        );
        assert!(neg_globstar.refers_to_captures());

        // Multiple trailing slashes in non-exact globs must match like `glob_regex` and `glob.ts`.
        let multi_slash = pats(&["src//"], Role::Referencing);
        assert!(multi_slash.is_match("src", &none()));
        assert!(multi_slash.is_match("src/a.ts", &none()));

        // `Item::Literal` (with `{capture}`) trims trailing slashes in non-exact mode too.
        let lit_slash = pats(&["src/features/{f}/"], Role::Referencing);
        let auth: Captures = [("f".to_string(), "auth".to_string())]
            .into_iter()
            .collect();
        assert!(lit_slash.is_match("src/features/auth", &auth));
        assert!(lit_slash.is_match("src/features/auth/index.ts", &auth));
        assert!(!lit_slash.is_match("src/features/auth-extra/index.ts", &auth));
    }
}
