//! Per-file dependency extraction.
//!
//! One file in, one [`FileFacts`] out. The oxc arena is owned by the caller and
//! can be reset as soon as [`extract`] returns, because facts own all their data.

mod comments;
mod css;
mod facts;
mod mdx;
mod sfc;
pub mod tool_config;
mod visitor;

use std::path::Path;
use std::sync::LazyLock;

use oxc_allocator::Allocator;
use oxc_parser::{ParseOptions, Parser};
use oxc_span::SourceType;
use oxcruise_core::{DepKinds, ModuleSystem, Span};

static FIND_REQUIRE: LazyLock<memchr::memmem::Finder<'static>> =
    LazyLock::new(|| memchr::memmem::Finder::new(b"require"));
static FIND_CREATE_REQUIRE: LazyLock<memchr::memmem::Finder<'static>> =
    LazyLock::new(|| memchr::memmem::Finder::new(b"createRequire"));
static FIND_IMPORT: LazyLock<memchr::memmem::Finder<'static>> =
    LazyLock::new(|| memchr::memmem::Finder::new(b"import"));
static FIND_WORKER: LazyLock<memchr::memmem::Finder<'static>> =
    LazyLock::new(|| memchr::memmem::Finder::new(b"Worker"));
static FIND_UNICODE_ESCAPE: LazyLock<memchr::memmem::Finder<'static>> =
    LazyLock::new(|| memchr::memmem::Finder::new(b"\\u"));

pub use facts::{
    ExportFact, ExportKind, ExtractOptions, FileFacts, ImportFact, RawDependency, SfcStyleLang,
    StylesheetContext, Suppression, UsedRefs,
};

/// Extensions oxcruise will parse as source.
pub const SOURCE_EXTENSIONS: &[&str] = &[
    "js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx", "vue", "svelte", "astro", "mdx",
];

/// Stylesheet extensions scanned for `@import`, `@use`, `@forward`, `@plugin`, `@config`, and `url(...)`.
pub const STYLESHEET_EXTENSIONS: &[&str] = &["css", "scss", "sass", "less"];

pub fn is_source_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| SOURCE_EXTENSIONS.contains(&e))
}

pub fn is_stylesheet_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| STYLESHEET_EXTENSIONS.contains(&e))
}

/// Whether `extract` can parse `path` (JS/TS/SFC/MDX source or stylesheet).
pub fn is_parseable_path(path: &Path) -> bool {
    is_source_path(path) || is_stylesheet_path(path)
}

/// Parse `source` and collect its dependencies.
///
/// `path` only selects the language (by extension); nothing is read from disk.
pub fn extract(
    path: &Path,
    source: &str,
    opts: &ExtractOptions,
    allocator: &Allocator,
) -> FileFacts {
    let mut builder = facts::FactsBuilder::new(source, opts);

    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if matches!(ext, "vue" | "svelte" | "astro") {
        let split = sfc::split(ext, source);
        for ext_script in split.external_scripts {
            builder.push_dep(
                ext_script.src,
                DepKinds::IMPORT,
                ModuleSystem::Esm,
                Span::new(ext_script.start as u32, ext_script.end as u32),
                ext_script.stmt_start as u32,
            );
            // Vue `<script src="./Comp.ts">` loads the component's default export.
            if ext == "vue" && builder.opts.symbols {
                builder.imports.push(ImportFact {
                    specifier: ext_script.src.to_string(),
                    imported: "default".to_string(),
                    local: None,
                    is_type: false,
                    module_system: ModuleSystem::Esm,
                    refs: UsedRefs::Opaque,
                });
            }
        }
        for block in split.blocks {
            parse_block(
                allocator,
                &source[block.start..block.end],
                block.start as u32,
                block.source_type,
                &mut builder,
            );
        }
        for ext_style in split.external_styles {
            builder.push_dep_with_context(
                ext_style.src,
                DepKinds::IMPORT,
                ModuleSystem::Esm,
                Span::new(ext_style.start as u32, ext_style.end as u32),
                ext_style.stmt_start as u32,
                StylesheetContext::Sfc(ext_style.lang),
            );
        }
        for style_block in split.style_blocks {
            css::extract_sfc_style(
                &source[style_block.start..style_block.end],
                style_block.start as u32,
                style_block.lang,
                &mut builder,
            );
        }
    } else if ext == "mdx" {
        mdx::extract(allocator, source, &mut builder);
    } else if matches!(ext, "css" | "scss" | "sass" | "less") {
        css::extract(source, &mut builder);
    } else {
        match SourceType::from_path(path) {
            Ok(st) => parse_block(allocator, source, 0, st, &mut builder),
            Err(e) => builder.parse_error = Some(e.to_string()),
        }
    }
    if builder.opts.symbols && matches!(ext, "vue" | "svelte" | "astro" | "mdx") {
        // Templates and MDX bodies use bindings the script/ESM blocks never mention,
        // so nothing can be narrowed.
        for i in &mut builder.imports {
            i.refs = UsedRefs::Opaque;
        }
        for e in &mut builder.exports {
            e.used_in_file = true;
            if ext == "mdx" && e.kind == ExportKind::Local {
                // Removing `export ` from `export const x = 1` in MDX turns it into Markdown prose.
                e.fix = None;
            }
        }
    }
    builder.finish()
}

pub(crate) fn parse_options() -> ParseOptions {
    ParseOptions {
        preserve_parens: false,
        build_module_record: true,
        ..Default::default()
    }
}

fn parse_block(
    allocator: &Allocator,
    text: &str,
    offset: u32,
    source_type: SourceType,
    builder: &mut facts::FactsBuilder<'_>,
) {
    let ret = Parser::new(allocator, text, source_type)
        .with_options(parse_options())
        .parse();
    if ret.fatal_error {
        let msg = ret
            .diagnostics
            .first()
            .map_or_else(|| "parse error".to_string(), |d| d.message.to_string());
        builder.parse_error.get_or_insert(msg);
        return;
    }
    collect_parsed(&ret, text, offset, builder);
}

pub(crate) fn collect_parsed(
    ret: &oxc_parser::ParserReturn<'_>,
    text: &str,
    offset: u32,
    builder: &mut facts::FactsBuilder<'_>,
) {
    let first = visitor::BlockStart {
        imports: builder.imports.len(),
        exports: builder.exports.len(),
    };
    let record = ret
        .module_record
        .as_ref()
        .expect("build_module_record is enabled");
    visitor::collect_module_record(record, offset, builder);
    let base_can_skip = !builder.opts.symbols
        && builder.opts.calls.is_empty()
        && record.has_module_syntax
        && record.import_metas.is_empty()
        && FIND_REQUIRE.find(text.as_bytes()).is_none()
        && FIND_CREATE_REQUIRE.find(text.as_bytes()).is_none()
        && FIND_WORKER.find(text.as_bytes()).is_none()
        && FIND_UNICODE_ESCAPE.find(text.as_bytes()).is_none()
        && (!ret.program.source_type.is_typescript()
            || !has_ts_import_type_candidate(text.as_bytes()));
    let skipped_ast = if base_can_skip {
        if record.dynamic_imports.is_empty() {
            true
        } else if !ret.program.source_type.is_typescript()
            && ret.program.comments.is_empty()
            && builder.suppressions.is_empty()
            && record
                .dynamic_imports
                .iter()
                .all(|di| simple_string_literal(text, di.module_request).is_some())
        {
            for di in &record.dynamic_imports {
                if let Some(spec) = simple_string_literal(text, di.module_request) {
                    builder.push_dep(
                        spec,
                        DepKinds::DYNAMIC_IMPORT,
                        ModuleSystem::Esm,
                        shift(di.module_request, offset),
                        di.span.start + offset,
                    );
                }
            }
            true
        } else {
            false
        }
    } else {
        false
    };
    if !skipped_ast {
        visitor::collect_ast(&ret.program, record, offset, first, builder);
    }
    comments::collect(&ret.program, text, offset, builder);
}

/// If `span` in `text` is a single- or double-quoted string literal with no escape sequences
/// and no inner matching quote, returns its unquoted contents.
fn simple_string_literal(text: &str, span: oxc_span::Span) -> Option<&str> {
    let raw = text.get(span.start as usize..span.end as usize)?;
    let bytes = raw.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let quote = bytes[0];
    if (quote != b'\'' && quote != b'"') || bytes[bytes.len() - 1] != quote {
        return None;
    }
    let inner = &raw[1..raw.len() - 1];
    if memchr::memchr2(quote, b'\\', inner.as_bytes()).is_some() {
        return None;
    }
    Some(inner)
}

/// True when `bytes` contains the keyword `import` followed (after optional whitespace or
/// comments) by `(`, catching TypeScript `import ('./types')`, `import\n('./types')`, and
/// `import/*c*/('./types')` type imports in the AST-skip fast path.
fn has_ts_import_type_candidate(bytes: &[u8]) -> bool {
    let mut offset = 0usize;
    while let Some(rel) = FIND_IMPORT.find(&bytes[offset..]) {
        let start = offset + rel;
        let mut i = start + b"import".len();
        offset = i;
        if start > 0 && is_ident_continue(bytes[start - 1]) {
            continue;
        }
        loop {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                if i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                break;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            break;
        }
        if bytes.get(i) == Some(&b'(') {
            return true;
        }
    }
    false
}

#[inline]
fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

pub(crate) fn collect_parsed_prefix(
    ret: &oxc_parser::ParserReturn<'_>,
    text: &str,
    cut: usize,
    leading_stmts: usize,
    offset: u32,
    builder: &mut facts::FactsBuilder<'_>,
) {
    let first = visitor::BlockStart {
        imports: builder.imports.len(),
        exports: builder.exports.len(),
    };
    let record = ret
        .module_record
        .as_ref()
        .expect("build_module_record is enabled");
    visitor::collect_module_record(record, offset, builder);
    visitor::collect_ast_stmts(
        &ret.program.body[..leading_stmts],
        record,
        offset,
        first,
        builder,
    );
    comments::collect_within(&ret.program, &text[..cut], cut as u32, offset, builder);
}

pub(crate) fn shift(span: oxc_span::Span, offset: u32) -> Span {
    Span::new(span.start + offset, span.end + offset)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use oxc_allocator::Allocator;

    use super::{ExtractOptions, extract, simple_string_literal};

    #[test]
    fn simple_string_literal_accepts_only_unescaped_quoted_strings() {
        let span = |s: &str| oxc_span::Span::new(0, s.len() as u32);
        assert_eq!(simple_string_literal("'./a'", span("'./a'")), Some("./a"));
        assert_eq!(
            simple_string_literal("\"./b\"", span("\"./b\"")),
            Some("./b")
        );
        assert_eq!(simple_string_literal("\"\"", span("\"\"")), Some(""));
        assert_eq!(simple_string_literal("'./é'", span("'./é'")), Some("./é"));

        // Must reject escapes, mismatched quotes, inner quotes (e.g. concat), templates, parens.
        assert_eq!(simple_string_literal("'./a\\nb'", span("'./a\\nb'")), None);
        assert_eq!(
            simple_string_literal("\"./a\\\"b\"", span("\"./a\\\"b\"")),
            None
        );
        assert_eq!(simple_string_literal("'./a\"", span("'./a\"")), None);
        assert_eq!(
            simple_string_literal("\"./a\" + \"./b\"", span("\"./a\" + \"./b\"")),
            None
        );
        assert_eq!(simple_string_literal("`./a`", span("`./a`")), None);
        assert_eq!(simple_string_literal("('./a')", span("('./a')")), None);
    }

    #[test]
    fn dynamic_import_fast_path_matches_ast_visitor() {
        let cases = [
            // Single and double quotes, mixed with static imports.
            "import a from './a';\nconst b = () => import('./b');\nconst c = () => import(\"./c\");\nexport { a, b, c };\n",
            // Empty specifier and duplicate specifiers.
            "export const f = () => [import(''), import('./dup'), import(\"./dup\")];\n",
            // Escape sequence forces AST fallback.
            "export const f = () => import('./a\\u0062');\n",
            // Template literal forces AST fallback.
            "export const f = () => import(`./tmpl`);\n",
            // Concatenation expression forces AST fallback.
            "export const f = () => import('./a' + './b');\n",
            // Parenthesized literal forces AST fallback.
            "export const f = () => import(('./paren'));\n",
            // Comments / suppressions force AST fallback.
            "export const f = () => {\n  // oxcruise-ignore-next-line no-foo\n  return import('./suppressed');\n};\n",
            // Dynamic import with options object.
            "export const f = () => import('./data.json', { with: { type: 'json' } });\n",
        ];

        let fast_opts = ExtractOptions {
            symbols: false,
            skip_bindings: true,
            ..Default::default()
        };
        // Adding a dummy `calls` entry disables `base_can_skip` so `DepsVisitor` always runs.
        let ast_opts = ExtractOptions {
            symbols: false,
            skip_bindings: true,
            calls: vec!["__force_ast_visitor__".to_string()],
            ..Default::default()
        };

        let alloc = Allocator::default();
        for src in cases {
            let fast = extract(Path::new("mod.js"), src, &fast_opts, &alloc);
            let ast = extract(Path::new("mod.js"), src, &ast_opts, &alloc);
            assert_eq!(fast, ast, "mismatch for source:\n{src}");
        }

        // TypeScript `import ('./types')` with whitespace alongside a whitespace dynamic import
        // must still traverse the AST so `visit_ts_import_type` records the type-only dependency.
        let ts_src = "export type T = import ('./types').T;\nexport const load = () => import ('./runtime');\n";
        let ts_fast = extract(Path::new("mod.ts"), ts_src, &fast_opts, &alloc);
        let ts_ast = extract(Path::new("mod.ts"), ts_src, &ast_opts, &alloc);
        assert_eq!(ts_fast, ts_ast, "TS whitespace import-type mismatch");
        assert!(
            ts_fast.deps.iter().any(|d| d.specifier == "./types"),
            "expected ./types import-type dependency to be recorded"
        );
        assert!(
            ts_fast.deps.iter().any(|d| d.specifier == "./runtime"),
            "expected ./runtime dynamic import dependency to be recorded"
        );
    }

    #[test]
    fn escaped_worker_and_url_dynamic_import_preserve_deps_and_symbols() {
        let alloc = Allocator::default();
        let no_symbols = ExtractOptions {
            symbols: false,
            skip_bindings: true,
            ..Default::default()
        };

        // Escaped `Worker` identifier must not bypass AST extraction when `symbols: false`.
        let worker_src = "export const w = new W\\u006frker('./w.js');\n";
        let wf = extract(Path::new("w.js"), worker_src, &no_symbols, &alloc);
        assert!(
            wf.deps
                .iter()
                .any(|d| d.specifier == "./w.js" && d.kinds.contains(super::DepKinds::WORKER)),
            "expected worker dep for escaped Worker: {:?}",
            wf.deps
        );

        // `import(new URL(...), options)` must still visit `options` when `symbols: false`.
        let opts_src = r#"
            export const load = () =>
                import(new URL("./data.json", import.meta.url), {
                    with: { type: require("type-provider") }
                });
        "#;
        let of = extract(Path::new("o.js"), opts_src, &no_symbols, &alloc);
        let data_deps: Vec<_> = of
            .deps
            .iter()
            .filter(|d| d.specifier == "./data.json")
            .collect();
        assert_eq!(
            data_deps.len(),
            1,
            "expected single URL+dynamic dep: {data_deps:?}"
        );
        assert!(
            of.deps.iter().any(|d| d.specifier == "type-provider"),
            "expected require() inside import options to be extracted: {:?}",
            of.deps
        );

        // `import(new URL(...))` with `symbols: true` must preserve symbol usage of `URL`
        // while suppressing duplicate bare `URL` dep emission.
        let sym_opts = ExtractOptions {
            symbols: true,
            ..Default::default()
        };
        let sym_src = r#"
            export class URL extends globalThis.URL {}
            export const load = () => import(new URL("./lazy.js", import.meta.url));
        "#;
        let sf = extract(Path::new("s.ts"), sym_src, &sym_opts, &alloc);
        let url_export = sf
            .exports
            .iter()
            .find(|e| e.name == "URL")
            .expect("URL export");
        assert!(
            url_export.used_in_file,
            "expected locally referenced exported URL class to have used_in_file=true"
        );
        let lazy_deps: Vec<_> = sf
            .deps
            .iter()
            .filter(|d| d.specifier == "./lazy.js")
            .collect();
        assert_eq!(
            lazy_deps.len(),
            1,
            "expected single ./lazy.js dep: {lazy_deps:?}"
        );
    }

    #[test]
    fn spaced_ts_import_type_is_not_skipped_when_symbols_disabled() {
        let alloc = Allocator::default();
        let no_symbols = ExtractOptions {
            symbols: false,
            skip_bindings: true,
            ..Default::default()
        };
        for src in [
            "export type T = import ('./types').T;\n",
            "export type T = import\n('./types').T;\n",
            "export type T = import/*comment*/('./types').T;\n",
            "export type T = typeof import ('./types');\n",
        ] {
            let facts = extract(Path::new("mod.ts"), src, &no_symbols, &alloc);
            assert!(
                facts.deps.iter().any(|d| d.specifier == "./types"),
                "missed ./types in {src:?}: {:?}",
                facts.deps
            );
        }
    }
}
