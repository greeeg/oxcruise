pub use oxcruise_core::ExportKind;
use oxcruise_core::{DepKinds, ExportFlags, ExportMember, LineIndex, Loc, ModuleSystem, Span};
use rustc_hash::FxHashMap;
use serde::Serialize;

/// What to look for beyond the syntax every file has. `JSDoc` imports, triple-slash directives
/// and `new URL("./x", import.meta.url)` are always extracted.
#[derive(Debug, Clone, Default)]
pub struct ExtractOptions {
    /// Callee names whose first string argument is a dependency, e.g. `jest.mock`.
    pub calls: Vec<String>,
    /// Also collect what is exported and which names of each import are used (for the
    /// `unused-*` rules). Costs an extra walk over identifier references, so it is opt-in.
    pub symbols: bool,
    /// Skip building `FileFacts::imports` and `FileFacts::exports` when `symbols` is false.
    /// Used by graph discovery, which discards those lists unless `symbols` is enabled.
    pub skip_bindings: bool,
    /// Custom `JSDoc` tag names (without leading `@`) to collect on exports in addition to the
    /// built-in `ExportFlags` tags. Empty by default so zero allocations happen on the hot path.
    pub custom_jsdoc_tags: Vec<String>,
}

/// Stylesheet language of an embedded SFC `<style>` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SfcStyleLang {
    Css,
    Sass,
    Less,
}

impl SfcStyleLang {
    pub fn as_ext(self) -> &'static str {
        match self {
            Self::Css => "css",
            Self::Sass => "scss",
            Self::Less => "less",
        }
    }
}

/// Disambiguates stylesheet references that use the same specifier with different resolution
/// rules (e.g. `@use './theme'` vs `@import url('./theme')` vs `@plugin 'pkg'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StylesheetContext {
    /// Default (JS/TS modules, or Sass/Less/CSS `@import`/`@use`/`@forward`).
    #[default]
    Default,
    /// CSS `url(...)` / `@import url(...)`: prefers `.css` over `.scss`/`.sass` and skips Sass partials.
    Url,
    /// `@plugin` / `@config`: JavaScript/TypeScript module resolved with the JS resolver first.
    JsModule,
    /// Embedded SFC `<style>` `@import`/`@use`/`@forward`/`@reference` or `<style src>`.
    Sfc(SfcStyleLang),
    /// Embedded SFC `<style>` `url(...)` / `@import url(...)`.
    SfcUrl(SfcStyleLang),
    /// Embedded SFC `<style>` `@plugin` / `@config`.
    SfcJsModule(SfcStyleLang),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RawDependency {
    pub specifier: String,
    /// Syntactic kinds only (`import`, `require`, `type-only`, ...). Resolution
    /// adds `local`, `npm-*`, `aliased-*`, ...
    pub kinds: DepKinds,
    pub module_system: ModuleSystem,
    pub span: Span,
    pub loc: Loc,
    /// Rules silenced for this dependency by a comment; `"*"` means all.
    pub suppressed: Vec<String>,
    /// Resolution context for stylesheet references; always `Default` for JS/TS files.
    #[serde(skip)]
    pub stylesheet_ctx: StylesheetContext,
}

impl RawDependency {
    pub fn is_type_only(&self) -> bool {
        self.kinds.contains(DepKinds::TYPE_ONLY)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Suppression {
    /// Rules named by the comment; empty means every rule.
    pub rules: Vec<String>,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExportFact {
    pub name: String,
    pub kind: ExportKind,
    pub from: Option<String>,
    pub is_type: bool,
    /// Name read from `from`: `a` in `export { a as b } from "x"`. Set with `symbols`.
    pub imported: Option<String>,
    /// Local binding of a `Local` export when different from `name` (or when `name == "default"`).
    /// Use [`ExportFact::local_name`] to read the effective local binding name.
    pub local: Option<String>,
    pub loc: Option<Loc>,
    /// Rules silenced for this export by a comment; `"*"` means all.
    pub suppressed: Vec<String>,
    /// Members of an exported enum or TypeScript namespace.
    pub members: Vec<ExportMember>,
    /// The local binding is referenced elsewhere in the file.
    pub used_in_file: bool,
    /// Earlier export of the same binding under another name.
    pub duplicate_of: Option<String>,
    /// Byte range to delete to remove this export from the file; set when that is safe.
    pub fix: Option<(u32, u32)>,
    /// Built-in `JSDoc` tags (`@public`, `@internal`, `@ignore`, `@alpha`, `@beta`, `@deprecated`).
    pub flags: ExportFlags,
    /// Custom `JSDoc` tags (without leading `@`) matched from `ExtractOptions::custom_jsdoc_tags`.
    /// Boxed behind `Option` so projects without custom tags pay only 8 bytes per export.
    pub tags: Option<Box<Vec<String>>>,
}

impl Serialize for ExportFact {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        // `local` is populated only when `ExtractOptions::symbols` is enabled (which also sets
        // `loc`); omit it when symbols were not collected to match pre-existing serialized facts.
        let local = if self.local.is_some() || self.loc.is_some() {
            self.local_name()
        } else {
            None
        };
        let len = 4
            + usize::from(self.imported.is_some())
            + usize::from(local.is_some())
            + usize::from(self.loc.is_some())
            + usize::from(!self.suppressed.is_empty())
            + usize::from(!self.members.is_empty())
            + usize::from(self.used_in_file)
            + usize::from(self.duplicate_of.is_some())
            + usize::from(self.fix.is_some())
            + usize::from(!self.flags.is_empty())
            + usize::from(self.tags.is_some());
        let mut s = serializer.serialize_struct("ExportFact", len)?;
        s.serialize_field("name", &self.name)?;
        s.serialize_field("kind", &self.kind)?;
        s.serialize_field("from", &self.from)?;
        s.serialize_field("is_type", &self.is_type)?;
        if let Some(v) = &self.imported {
            s.serialize_field("imported", v)?;
        }
        if let Some(v) = local {
            s.serialize_field("local", v)?;
        }
        if let Some(v) = &self.loc {
            s.serialize_field("loc", v)?;
        }
        if !self.suppressed.is_empty() {
            s.serialize_field("suppressed", &self.suppressed)?;
        }
        if !self.members.is_empty() {
            s.serialize_field("members", &self.members)?;
        }
        if self.used_in_file {
            s.serialize_field("used_in_file", &self.used_in_file)?;
        }
        if let Some(v) = &self.duplicate_of {
            s.serialize_field("duplicate_of", v)?;
        }
        if let Some(v) = &self.fix {
            s.serialize_field("fix", v)?;
        }
        if !self.flags.is_empty() {
            s.serialize_field("flags", &self.flags)?;
        }
        if let Some(v) = &self.tags {
            s.serialize_field("tags", v)?;
        }
        s.end()
    }
}

impl ExportFact {
    pub(crate) fn new(name: String, kind: ExportKind, from: Option<String>, is_type: bool) -> Self {
        Self {
            name,
            kind,
            from,
            is_type,
            imported: None,
            local: None,
            loc: None,
            suppressed: vec![],
            members: vec![],
            used_in_file: false,
            duplicate_of: None,
            fix: None,
            flags: ExportFlags::empty(),
            tags: None,
        }
    }

    /// Effective local binding name of a `Local` export (falling back to `name` when unaliased).
    #[inline]
    pub fn local_name(&self) -> Option<&str> {
        if self.kind != ExportKind::Local {
            return None;
        }
        match self.local.as_deref() {
            Some(l) => Some(l),
            None if self.name != "default" => Some(self.name.as_str()),
            None => None,
        }
    }
}

/// How the file uses an imported binding.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub enum UsedRefs {
    /// Used in a way that cannot be narrowed (or not analysed).
    #[default]
    Opaque,
    /// Only ever read as `binding.member`; empty when the binding is never referenced.
    Members(Vec<String>),
}

impl UsedRefs {
    pub(crate) fn is_opaque(&self) -> bool {
        matches!(self, Self::Opaque)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportFact {
    pub specifier: String,
    /// `default`, `*` or the exported name.
    pub imported: String,
    /// Local binding name when different from `imported` (aliased, default, or namespace import).
    /// `None` when `local == imported`, avoiding a duplicate heap allocation.
    pub local: Option<String>,
    pub is_type: bool,
    pub module_system: ModuleSystem,
    pub refs: UsedRefs,
}

impl Serialize for ImportFact {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let len = if self.refs.is_opaque() { 4 } else { 5 };
        let mut s = serializer.serialize_struct("ImportFact", len)?;
        s.serialize_field("specifier", &self.specifier)?;
        s.serialize_field("imported", &self.imported)?;
        s.serialize_field("local", self.local_name())?;
        s.serialize_field("is_type", &self.is_type)?;
        if !self.refs.is_opaque() {
            s.serialize_field("refs", &self.refs)?;
        }
        s.end()
    }
}

impl ImportFact {
    /// Effective local binding name in the importing file.
    #[inline]
    pub fn local_name(&self) -> &str {
        self.local.as_deref().unwrap_or(&self.imported)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct FileFacts {
    pub deps: Vec<RawDependency>,
    /// `oxcruise-ignore-file` comments.
    pub file_suppressions: Vec<Suppression>,
    pub exports: Vec<ExportFact>,
    pub imports: Vec<ImportFact>,
    pub has_module_syntax: bool,
    pub parse_error: Option<String>,
}

/// A dependency before location lookup and deduplication.
pub(crate) struct PendingDep {
    pub specifier: String,
    pub kinds: DepKinds,
    pub module_system: ModuleSystem,
    pub span: Span,
    /// Start of the enclosing statement, used to attach `ignore-next-line`.
    pub stmt_start: u32,
    pub stylesheet_ctx: StylesheetContext,
}

pub(crate) struct PendingSuppression {
    pub kind: SuppressionKind,
    pub rules: Vec<String>,
    /// Byte offset where the comment starts and ends.
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SuppressionKind {
    NextLine,
    Line,
    File,
}

pub(crate) struct FactsBuilder<'s> {
    pub source: &'s str,
    line_index: std::cell::OnceCell<LineIndex<'s>>,
    pub opts: &'s ExtractOptions,
    pub deps: Vec<PendingDep>,
    pub suppressions: Vec<PendingSuppression>,
    /// Built-in `JSDoc` export tags: `(comment_end_offset, flags)` (8 bytes/entry).
    pub jsdoc_tags: Vec<(u32, ExportFlags)>,
    /// Custom `JSDoc` export tags: `(comment_end_offset, tags)`; empty when no custom tags are requested.
    pub jsdoc_custom_tags: Vec<(u32, Vec<String>)>,
    pub exports: Vec<ExportFact>,
    /// `(name start, specifier start, statement start)` of each export, in step with `exports`.
    pub export_pos: Vec<(u32, u32, u32)>,
    pub imports: Vec<ImportFact>,
    pub has_module_syntax: bool,
    pub parse_error: Option<String>,
}

impl<'s> FactsBuilder<'s> {
    pub(crate) fn new(source: &'s str, opts: &'s ExtractOptions) -> Self {
        Self {
            source,
            line_index: std::cell::OnceCell::new(),
            opts,
            deps: vec![],
            suppressions: vec![],
            jsdoc_tags: vec![],
            jsdoc_custom_tags: vec![],
            exports: vec![],
            export_pos: vec![],
            imports: vec![],
            has_module_syntax: false,
            parse_error: None,
        }
    }

    pub(crate) fn line_index(&self) -> &LineIndex<'s> {
        self.line_index.get_or_init(|| LineIndex::new(self.source))
    }

    pub(crate) fn push_dep(
        &mut self,
        specifier: &str,
        kinds: DepKinds,
        module_system: ModuleSystem,
        span: Span,
        stmt_start: u32,
    ) {
        self.push_dep_with_context(
            specifier,
            kinds,
            module_system,
            span,
            stmt_start,
            StylesheetContext::Default,
        );
    }

    pub(crate) fn push_dep_with_context(
        &mut self,
        specifier: &str,
        kinds: DepKinds,
        module_system: ModuleSystem,
        span: Span,
        stmt_start: u32,
        stylesheet_ctx: StylesheetContext,
    ) {
        if specifier.is_empty() {
            return;
        }
        self.deps.push(PendingDep {
            specifier: specifier.to_string(),
            kinds,
            module_system,
            span,
            stmt_start,
            stylesheet_ctx,
        });
    }

    pub(crate) fn finish(mut self) -> FileFacts {
        let has_suppressions = !self.suppressions.is_empty();
        let mut file_suppressions = vec![];
        let mut supp_end_lines: Vec<u32> = vec![];
        if has_suppressions {
            let li = self.line_index();
            supp_end_lines.reserve(self.suppressions.len());
            for s in &self.suppressions {
                supp_end_lines.push(li.loc(s.end.saturating_sub(1).max(s.start)).line);
                if s.kind == SuppressionKind::File {
                    file_suppressions.push(Suppression {
                        rules: s.rules.clone(),
                        loc: li.loc(s.start),
                    });
                }
            }
        }

        // Dedupe on (specifier, module system, type-only): kinds merge and the
        // first occurrence wins the location. A rule stays suppressed only if
        // every occurrence suppresses it, so one unsuppressed `import` of the
        // same module is never hidden by a suppressed sibling.
        let mut pending = std::mem::take(&mut self.deps);
        let mut deps: Vec<RawDependency> = Vec::with_capacity(pending.len());
        if !pending.is_empty() {
            if pending.len() > 1
                && !pending
                    .windows(2)
                    .all(|w| w[0].span.start <= w[1].span.start)
            {
                pending.sort_by_key(|d| d.span.start);
            }
            if !has_suppressions {
                let mut cursor = LineCursor::new(self.source.as_bytes());
                if pending.len() <= 12 {
                    for d in pending {
                        let is_type = d.kinds.contains(DepKinds::TYPE_ONLY);
                        if let Some(existing) = deps.iter_mut().find(|e| {
                            e.module_system == d.module_system
                                && e.is_type_only() == is_type
                                && e.stylesheet_ctx == d.stylesheet_ctx
                                && e.specifier == d.specifier
                        }) {
                            existing.kinds |= d.kinds;
                        } else {
                            deps.push(RawDependency {
                                loc: cursor.loc(d.span.start),
                                specifier: d.specifier,
                                kinds: d.kinds,
                                module_system: d.module_system,
                                span: d.span,
                                suppressed: vec![],
                                stylesheet_ctx: d.stylesheet_ctx,
                            });
                        }
                    }
                } else {
                    // Dedupe borrowing `&str` directly from `pending` (zero `String::clone()`).
                    let mut kept: Vec<usize> = Vec::with_capacity(pending.len());
                    let mut merged_kinds: Vec<DepKinds> = Vec::with_capacity(pending.len());
                    {
                        let mut index: FxHashMap<
                            (&str, ModuleSystem, bool, StylesheetContext),
                            usize,
                        > = FxHashMap::with_capacity_and_hasher(pending.len(), Default::default());
                        for (i, d) in pending.iter().enumerate() {
                            let key = (
                                d.specifier.as_str(),
                                d.module_system,
                                d.kinds.contains(DepKinds::TYPE_ONLY),
                                d.stylesheet_ctx,
                            );
                            match index.get(&key) {
                                Some(&out_i) => {
                                    merged_kinds[out_i] |= d.kinds;
                                }
                                None => {
                                    let out_i = kept.len();
                                    index.insert(key, out_i);
                                    kept.push(i);
                                    merged_kinds.push(d.kinds);
                                }
                            }
                        }
                    }
                    let mut next = 0usize;
                    for (i, d) in pending.into_iter().enumerate() {
                        if next < kept.len() && kept[next] == i {
                            deps.push(RawDependency {
                                loc: cursor.loc(d.span.start),
                                specifier: d.specifier,
                                kinds: merged_kinds[next],
                                module_system: d.module_system,
                                span: d.span,
                                suppressed: vec![],
                                stylesheet_ctx: d.stylesheet_ctx,
                            });
                            next += 1;
                        }
                    }
                }
            } else {
                let li = self.line_index();
                let mut kept: Vec<usize> = Vec::with_capacity(pending.len());
                let mut merged_kinds: Vec<DepKinds> = Vec::with_capacity(pending.len());
                let mut occurrences: Vec<Vec<Vec<String>>> = Vec::with_capacity(pending.len());
                {
                    let mut index: FxHashMap<(&str, ModuleSystem, bool, StylesheetContext), usize> =
                        FxHashMap::with_capacity_and_hasher(pending.len(), Default::default());
                    for (i, d) in pending.iter().enumerate() {
                        let suppressed = self.suppressions_at_cached(
                            d.span.start,
                            d.stmt_start,
                            &supp_end_lines,
                        );
                        let key = (
                            d.specifier.as_str(),
                            d.module_system,
                            d.kinds.contains(DepKinds::TYPE_ONLY),
                            d.stylesheet_ctx,
                        );
                        match index.get(&key) {
                            Some(&out_i) => {
                                merged_kinds[out_i] |= d.kinds;
                                occurrences[out_i].push(suppressed);
                            }
                            None => {
                                let out_i = kept.len();
                                index.insert(key, out_i);
                                kept.push(i);
                                merged_kinds.push(d.kinds);
                                occurrences.push(vec![suppressed]);
                            }
                        }
                    }
                }
                let mut next = 0usize;
                for (i, d) in pending.into_iter().enumerate() {
                    if next < kept.len() && kept[next] == i {
                        deps.push(RawDependency {
                            loc: li.loc(d.span.start),
                            specifier: d.specifier,
                            kinds: merged_kinds[next],
                            module_system: d.module_system,
                            span: d.span,
                            suppressed: intersect_suppressions(&occurrences[next]),
                            stylesheet_ctx: d.stylesheet_ctx,
                        });
                        next += 1;
                    }
                }
            }
        }

        let mut exports = std::mem::take(&mut self.exports);
        if self.opts.symbols && !exports.is_empty() {
            if !has_suppressions
                && self.jsdoc_tags.is_empty()
                && self.jsdoc_custom_tags.is_empty()
                && self.line_index.get().is_none()
            {
                let monotonic = self.export_pos.windows(2).all(|w| w[0].0 <= w[1].0);
                if monotonic {
                    let mut cursor = LineCursor::new(self.source.as_bytes());
                    for (e, &(at, _, _)) in exports.iter_mut().zip(&self.export_pos) {
                        e.loc = Some(cursor.loc(at));
                    }
                } else {
                    let mut order: Vec<usize> = (0..exports.len()).collect();
                    order.sort_unstable_by_key(|&i| self.export_pos[i].0);
                    let mut cursor = LineCursor::new(self.source.as_bytes());
                    for i in order {
                        exports[i].loc = Some(cursor.loc(self.export_pos[i].0));
                    }
                }
            } else {
                let li = self.line_index();
                let jsdoc_tag_lines: Vec<u32> = self
                    .jsdoc_tags
                    .iter()
                    .map(|&(end, _)| li.loc(end).line)
                    .collect();
                let jsdoc_custom_lines: Vec<u32> = self
                    .jsdoc_custom_tags
                    .iter()
                    .map(|(end, _)| li.loc(*end).line)
                    .collect();
                for (e, &(at, spec, stmt)) in exports.iter_mut().zip(&self.export_pos) {
                    let loc = li.loc(at);
                    e.loc = Some(loc);
                    if has_suppressions {
                        e.suppressed = self.suppressions_at_cached(at, stmt, &supp_end_lines);
                        for m in &mut e.members {
                            m.suppressed =
                                self.suppressions_at_line(m.loc.line, m.loc.line, &supp_end_lines);
                        }
                    }
                    if !jsdoc_tag_lines.is_empty() || !jsdoc_custom_lines.is_empty() {
                        let stmt_line = if stmt == at {
                            loc.line
                        } else {
                            li.loc(stmt).line
                        };
                        let spec_line = if spec == at {
                            loc.line
                        } else if spec == stmt {
                            stmt_line
                        } else {
                            li.loc(spec).line
                        };
                        let lo_line = stmt_line.min(spec_line).min(loc.line).saturating_sub(1);
                        let hi_line = stmt_line.max(spec_line).max(loc.line);
                        if !jsdoc_tag_lines.is_empty() {
                            let start = jsdoc_tag_lines.partition_point(|&l| l < lo_line);
                            for (&(end, flags), &end_line) in self.jsdoc_tags[start..]
                                .iter()
                                .zip(&jsdoc_tag_lines[start..])
                            {
                                if end_line > hi_line {
                                    break;
                                }
                                if jsdoc_attaches_to_export(
                                    self.source,
                                    end,
                                    end_line,
                                    spec,
                                    spec_line,
                                    at,
                                    loc.line,
                                    stmt,
                                    stmt_line,
                                ) {
                                    e.flags |= flags;
                                }
                            }
                        }
                        if !jsdoc_custom_lines.is_empty() {
                            let start = jsdoc_custom_lines.partition_point(|&l| l < lo_line);
                            for ((end, custom), &end_line) in self.jsdoc_custom_tags[start..]
                                .iter()
                                .zip(&jsdoc_custom_lines[start..])
                            {
                                if end_line > hi_line {
                                    break;
                                }
                                if jsdoc_attaches_to_export(
                                    self.source,
                                    *end,
                                    end_line,
                                    spec,
                                    spec_line,
                                    at,
                                    loc.line,
                                    stmt,
                                    stmt_line,
                                ) {
                                    let dst = e.tags.get_or_insert_with(|| Box::new(Vec::new()));
                                    for tag in custom.iter() {
                                        if !dst.contains(tag) {
                                            dst.push(tag.clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if exports.len() > 1 {
                #[derive(Hash, PartialEq, Eq)]
                enum BindingKey<'a> {
                    Local(&'a str, bool),
                    Reexport(&'a str, &'a str, bool),
                    Namespace(&'a str, bool),
                }

                fn binding_key(e: &ExportFact) -> Option<BindingKey<'_>> {
                    match e.kind {
                        ExportKind::Local => e
                            .local_name()
                            .filter(|l| !l.starts_with('*'))
                            .map(|l| BindingKey::Local(l, e.is_type)),
                        ExportKind::Reexport => e
                            .from
                            .as_deref()
                            .zip(e.imported.as_deref())
                            .map(|(from, imp)| BindingKey::Reexport(from, imp, e.is_type)),
                        ExportKind::Namespace => e
                            .from
                            .as_deref()
                            .map(|from| BindingKey::Namespace(from, e.is_type)),
                        ExportKind::Star => None,
                    }
                }

                if exports.len() <= 8 {
                    for idx in 1..exports.len() {
                        let Some(key) = binding_key(&exports[idx]) else {
                            continue;
                        };
                        let mut first_any = None;
                        let mut first_named = None;
                        for (j, prev) in exports[..idx].iter().enumerate() {
                            if binding_key(prev).as_ref() == Some(&key) {
                                first_any.get_or_insert(j);
                                if prev.name != "default" {
                                    first_named.get_or_insert(j);
                                    break;
                                }
                            }
                        }
                        let dup = if exports[idx].name == "default" {
                            first_any.filter(|&j| exports[j].name != "default")
                        } else if let Some(named_idx) = first_named {
                            (exports[named_idx].name != exports[idx].name).then_some(named_idx)
                        } else {
                            first_any.filter(|&j| exports[j].name != exports[idx].name)
                        };
                        if let Some(first_idx) = dup {
                            exports[idx].duplicate_of = Some(exports[first_idx].name.clone());
                        }
                    }
                } else {
                    let mut first_of: FxHashMap<BindingKey<'_>, (Option<usize>, Option<usize>)> =
                        FxHashMap::with_capacity_and_hasher(exports.len(), Default::default());
                    let mut duplicates: Vec<(usize, usize)> = vec![];
                    for (idx, e) in exports.iter().enumerate() {
                        if let Some(key) = binding_key(e) {
                            let (first_any, first_named) = first_of.entry(key).or_default();
                            if e.name == "default" {
                                if let Some(first_idx) = *first_any
                                    && exports[first_idx].name != "default"
                                {
                                    duplicates.push((idx, first_idx));
                                }
                                first_any.get_or_insert(idx);
                            } else {
                                if let Some(named_idx) = *first_named {
                                    if exports[named_idx].name != e.name {
                                        duplicates.push((idx, named_idx));
                                    }
                                } else if let Some(any_idx) = *first_any
                                    && exports[any_idx].name != e.name
                                {
                                    duplicates.push((idx, any_idx));
                                }
                                first_any.get_or_insert(idx);
                                first_named.get_or_insert(idx);
                            }
                        }
                    }
                    for (idx, first_idx) in duplicates {
                        let first_name = exports[first_idx].name.clone();
                        exports[idx].duplicate_of = Some(first_name);
                    }
                }
            }
        }

        FileFacts {
            deps,
            file_suppressions,
            exports,
            imports: self.imports,
            has_module_syntax: self.has_module_syntax,
            parse_error: self.parse_error,
        }
    }

    /// Rules silenced for the thing starting at `at` inside the statement starting at `stmt_start`.
    fn suppressions_at_cached(
        &self,
        at: u32,
        stmt_start: u32,
        supp_end_lines: &[u32],
    ) -> Vec<String> {
        let li = self.line_index();
        let dep_line = li.loc(at).line;
        let stmt_line = li.loc(stmt_start).line;
        self.suppressions_at_line(dep_line, stmt_line, supp_end_lines)
    }

    fn suppressions_at_line(
        &self,
        dep_line: u32,
        stmt_line: u32,
        supp_end_lines: &[u32],
    ) -> Vec<String> {
        let mut out = vec![];
        for (s, &end_line) in self.suppressions.iter().zip(supp_end_lines) {
            let hit = match s.kind {
                SuppressionKind::NextLine => end_line + 1 == stmt_line || end_line + 1 == dep_line,
                SuppressionKind::Line => end_line == dep_line || end_line == stmt_line,
                SuppressionKind::File => false,
            };
            if hit {
                if s.rules.is_empty() {
                    out.push("*".to_string());
                } else {
                    out.extend(s.rules.iter().cloned());
                }
            }
        }
        out
    }
}

/// Rules suppressed in every occurrence; `"*"` in an occurrence matches any rule.
fn intersect_suppressions(occurrences: &[Vec<String>]) -> Vec<String> {
    let covers = |set: &Vec<String>, rule: &str| set.iter().any(|r| r == "*" || r == rule);
    if occurrences.iter().all(|o| o.iter().any(|r| r == "*")) {
        return vec!["*".to_string()];
    }
    let mut out: Vec<String> = vec![];
    for rule in occurrences.iter().flatten().filter(|r| *r != "*") {
        if !out.contains(rule) && occurrences.iter().all(|o| covers(o, rule)) {
            out.push(rule.clone());
        }
    }
    out
}

/// Zero-allocation forward line/column cursor for monotonically increasing byte offsets.
struct LineCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
    line: u32,
    col: u32,
}

impl<'a> LineCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    fn loc(&mut self, offset: u32) -> Loc {
        let target = (offset as usize).min(self.bytes.len());
        debug_assert!(
            target >= self.pos,
            "LineCursor requires monotonically non-decreasing offsets"
        );
        while self.pos < target {
            match memchr::memchr(b'\n', &self.bytes[self.pos..target]) {
                Some(rel) => {
                    self.line += 1;
                    self.pos += rel + 1;
                    self.col = 1;
                }
                None => {
                    self.col += oxcruise_core::utf8_col(&self.bytes[self.pos..target]) - 1;
                    self.pos = target;
                }
            }
        }
        Loc {
            line: self.line,
            col: self.col,
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn jsdoc_attaches_to_export(
    source: &str,
    end: u32,
    end_line: u32,
    spec: u32,
    spec_line: u32,
    at: u32,
    loc_line: u32,
    stmt: u32,
    stmt_line: u32,
) -> bool {
    if end <= stmt {
        (end_line == stmt_line || end_line + 1 == stmt_line)
            && source
                .get(end as usize..stmt as usize)
                .is_some_and(only_whitespace_or_comments)
    } else if end <= spec {
        (end_line == spec_line || end_line + 1 == spec_line)
            && source
                .get(end as usize..spec as usize)
                .is_some_and(no_specifier_separator)
    } else if end <= at {
        (end_line == loc_line || end_line + 1 == loc_line)
            && source
                .get(end as usize..at as usize)
                .is_some_and(no_specifier_separator)
    } else {
        false
    }
}

fn skip_line_comment(s: &str, mut i: usize) -> usize {
    let bytes = s.as_bytes();
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' || b == b'\r' {
            return i + 1;
        }
        if b >= 0x80
            && let Some(c) = s[i..].chars().next()
        {
            i += c.len_utf8();
            if matches!(c, '\u{2028}' | '\u{2029}') {
                return i;
            }
        } else {
            i += 1;
        }
    }
    i
}

fn only_whitespace_or_comments(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c => i += 1,
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                i = skip_line_comment(s, i + 2);
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                let mut closed = false;
                while i + 1 < bytes.len() {
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return false;
                }
            }
            b if b >= 0x80 => {
                let Some(c) = s[i..].chars().next() else {
                    return false;
                };
                if !oxc_syntax::identifier::is_white_space_single_line(c)
                    && !matches!(c, '\u{2028}' | '\u{2029}')
                {
                    return false;
                }
                i += c.len_utf8();
            }
            _ => return false,
        }
    }
    true
}

fn no_specifier_separator(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b',' | b';' => return false,
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                i = skip_line_comment(s, i + 2);
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                let mut closed = false;
                while i + 1 < bytes.len() {
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return false;
                }
            }
            _ => i += 1,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::intersect_suppressions;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(std::string::ToString::to_string).collect()
    }

    #[test]
    fn intersection() {
        assert_eq!(intersect_suppressions(&[v(&["a", "b"])]), v(&["a", "b"]));
        assert_eq!(
            intersect_suppressions(&[v(&["a", "b"]), v(&["b"])]),
            v(&["b"])
        );
        assert_eq!(intersect_suppressions(&[v(&["a"]), v(&[])]), v(&[]));
        assert_eq!(intersect_suppressions(&[v(&["*"]), v(&["a"])]), v(&["a"]));
        assert_eq!(intersect_suppressions(&[v(&["*"]), v(&["*"])]), v(&["*"]));
    }

    #[test]
    fn jsdoc_tags_require_tag_boundary_and_attach_only_to_target_declaration() {
        use std::path::Path;

        use oxcruise_core::ExportFlags;

        use crate::{ExtractOptions, extract};

        let opts = ExtractOptions {
            symbols: true,
            custom_jsdoc_tags: vec!["keep".into()],
            ..Default::default()
        };
        let src = r#"
/** Contact support@beta.example or team@keep.org */
export const emailDoc = 1;

/** @beta */
export const realBeta = 2;

/** @public @keep */ export const inlineA = 3;
export const nextLineB = 4;

/** @keep */
export const aboveA = 5;
export const aboveB = 6;

const x = 1, y = 2, aliasSrc = 3, aliasOther = 4;
export { /** @keep */ x, y };
export { /** @public */ aliasSrc
  as
  aliasDst,
  aliasOther
};
"#;
        let allocator = oxc_allocator::Allocator::default();
        let facts = extract(Path::new("a.ts"), src, &opts, &allocator);
        let by_name = |name: &str| {
            facts
                .exports
                .iter()
                .find(|e| e.name == name)
                .unwrap_or_else(|| panic!("missing export {name}"))
        };

        // Email addresses must not trigger `@beta` or custom `@keep`.
        assert!(!by_name("emailDoc").flags.contains(ExportFlags::BETA));
        assert!(by_name("emailDoc").tags.is_none());

        // Real JSDoc `@beta` tag still works.
        assert!(by_name("realBeta").flags.contains(ExportFlags::BETA));

        // Inline JSDoc before `inlineA` must not bleed onto `nextLineB`.
        assert!(by_name("inlineA").flags.contains(ExportFlags::PUBLIC));
        assert_eq!(by_name("inlineA").tags.as_deref(), Some(&v(&["keep"])));
        assert!(by_name("nextLineB").flags.is_empty());
        assert!(by_name("nextLineB").tags.is_none());

        // Comment directly above `aboveA` attaches only to `aboveA`.
        assert_eq!(by_name("aboveA").tags.as_deref(), Some(&v(&["keep"])));
        assert!(by_name("aboveB").tags.is_none());

        // Specifier-level JSDoc attaches only to `x`, not `y`.
        assert_eq!(by_name("x").tags.as_deref(), Some(&v(&["keep"])));
        assert!(by_name("y").tags.is_none());

        // Multiline aliased specifier retains its JSDoc without bleeding to adjacent specifiers.
        assert!(by_name("aliasDst").flags.contains(ExportFlags::PUBLIC));
        assert!(by_name("aliasOther").flags.is_empty());
    }

    #[test]
    fn jsdoc_recognizes_javascript_whitespace_between_comment_and_export() {
        use std::path::Path;

        use oxcruise_core::ExportFlags;

        use crate::{ExtractOptions, extract};

        let opts = ExtractOptions {
            symbols: true,
            ..Default::default()
        };
        let src = concat!(
            "/** @public */\u{00a0}export const nbsp = 1;\n",
            "/** @public */\x0bexport const vt = 2;\n",
            "/** @public */\x0cexport const ff = 3;\n",
            "/** @public */\u{feff}export const bom = 4;\n",
            "/** @public */ const gap = 0; export const afterGap = 5;\n",
            "/** @public */ // note\r const afterCr = 0; export const blockedAfterCr = 6;\n",
        );
        let allocator = oxc_allocator::Allocator::default();
        let facts = extract(Path::new("ws.ts"), src, &opts, &allocator);
        let by_name = |name: &str| {
            facts
                .exports
                .iter()
                .find(|e| e.name == name)
                .unwrap_or_else(|| panic!("missing export {name}"))
        };

        assert!(by_name("nbsp").flags.contains(ExportFlags::PUBLIC));
        assert!(by_name("vt").flags.contains(ExportFlags::PUBLIC));
        assert!(by_name("ff").flags.contains(ExportFlags::PUBLIC));
        assert!(by_name("bom").flags.contains(ExportFlags::PUBLIC));
        assert!(!by_name("afterGap").flags.contains(ExportFlags::PUBLIC));
        assert!(
            !by_name("blockedAfterCr")
                .flags
                .contains(ExportFlags::PUBLIC)
        );
    }

    #[test]
    fn line_cursor_symbols_matches_line_index_including_crlf_and_reexports() {
        use std::path::Path;

        use oxcruise_core::LineIndex;

        use crate::{ExtractOptions, extract};

        // Re-exports (`indirect_export_entries`) and star exports appear *before* local exports
        // in source order, making `export_pos` non-monotonic. Also includes CRLF and multi-line.
        let cases = [
            // Monotonic local exports, multi-line.
            "import { a } from './a';\n\nexport const x = a;\nexport function y() {\n  return 1;\n}\nexport default y;\n",
            // CRLF line endings + non-monotonic export_pos (star -> reexport -> local).
            "export * from './star';\r\nexport { foo as bar } from './reexp';\r\nexport const localA = 1;\r\nexport type LocalT = string;\r\n",
            // Mixed import/re-export/local with multiple specifiers on separate lines.
            "import { m } from './m';\nexport {\n  alpha,\n  beta as gamma,\n} from './ab';\nexport const z = m;\n",
            // Non-ASCII characters (2-byte and 4-byte UTF-8) before imports and exports.
            "/* é */ import { a } from './é';\n/* 🚀 */ export const x = a;\n",
            // Multiple Unicode-containing imports and exports on a single line.
            "/* é */ import { a } from './é'; /* 中 */ import { b } from './🚀'; export const x = a, y = b;\n",
        ];

        let opts = ExtractOptions {
            symbols: true,
            ..Default::default()
        };
        let alloc = oxc_allocator::Allocator::default();

        for src in cases {
            let facts = extract(Path::new("file.ts"), src, &opts, &alloc);
            let li = LineIndex::new(src);

            for dep in &facts.deps {
                assert_eq!(dep.loc, li.loc(dep.span.start), "dep loc mismatch:\n{src}");
            }

            // Compare export locs against forcing the LineIndex path via a trailing unrelated
            // suppression comment (which does not affect any line before it).
            let with_comment = format!("{src}\n// oxcruise-ignore-line __dummy__\n");
            let facts_li = extract(Path::new("file.ts"), &with_comment, &opts, &alloc);
            assert_eq!(facts.exports.len(), facts_li.exports.len());
            for (a, b) in facts.exports.iter().zip(&facts_li.exports) {
                assert_eq!(a.name, b.name);
                assert_eq!(a.loc, b.loc, "export loc mismatch for {}:\n{src}", a.name);
            }
        }
    }

    #[test]
    fn line_cursor_matches_line_index_across_unicode_newlines_and_repeated_offsets() {
        use oxcruise_core::LineIndex;

        use super::LineCursor;

        let src = "/* é */ a; /* 中 */ b; /* 🚀 */ c\r\n\n/* αβγ */ d; e\n";
        let li = LineIndex::new(src);

        // Step through every byte offset (including mid-UTF-8-char and past-EOF offsets)
        // and repeat each offset twice to exercise the no-op path.
        let mut cursor = LineCursor::new(src.as_bytes());
        for offset in 0..=(src.len() as u32 + 2) {
            let expected = li.loc(offset);
            assert_eq!(cursor.loc(offset), expected, "offset {offset}");
            assert_eq!(cursor.loc(offset), expected, "repeated offset {offset}");
        }

        // Also test jumping across multiple lines and directly into a Unicode-containing line.
        let mut jump_cursor = LineCursor::new(src.as_bytes());
        for offset in [
            0u32,
            src.find("b;").unwrap() as u32,
            src.find("d;").unwrap() as u32,
            src.find("e\n").unwrap() as u32,
            src.len() as u32,
        ] {
            assert_eq!(
                jump_cursor.loc(offset),
                li.loc(offset),
                "jump offset {offset}"
            );
        }
    }

    #[test]
    fn duplicate_export_detection_matches_for_small_and_large_export_lists() {
        use std::path::Path;

        use crate::{ExtractOptions, extract};

        let base = "\
const v = 1;
export default v;
export { v as named1, v as named2 };
export { a as r1, a as r2 } from './dep';
";
        let opts = ExtractOptions {
            symbols: true,
            ..Default::default()
        };
        let alloc = oxc_allocator::Allocator::default();

        // <= 8 exports (inline scan path)
        let small = extract(Path::new("small.ts"), base, &opts, &alloc);
        // > 8 exports (FxHashMap path)
        let large_src =
            format!("{base}\nexport const e1 = 1, e2 = 2, e3 = 3, e4 = 4, e5 = 5, e6 = 6;\n");
        let large = extract(Path::new("large.ts"), &large_src, &opts, &alloc);

        fn dups(exports: &[super::ExportFact]) -> Vec<(&str, Option<&str>)> {
            exports
                .iter()
                .filter(|e| !e.name.starts_with('e'))
                .map(|e| (e.name.as_str(), e.duplicate_of.as_deref()))
                .collect()
        }
        assert_eq!(dups(&small.exports), dups(&large.exports));
        assert!(
            small
                .exports
                .iter()
                .any(|e| e.name == "named1" && e.duplicate_of.as_deref() == Some("default"))
        );
        assert!(
            small
                .exports
                .iter()
                .any(|e| e.name == "named2" && e.duplicate_of.as_deref() == Some("named1"))
        );
        assert!(
            small
                .exports
                .iter()
                .any(|e| e.name == "r2" && e.duplicate_of.as_deref() == Some("r1"))
        );
    }
}
