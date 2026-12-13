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

use oxc_allocator::Allocator;
use oxc_parser::{ParseOptions, Parser};
use oxc_span::SourceType;
use oxcruise_core::Span;

pub use facts::{
    ExportFact, ExportKind, ExtractOptions, FileFacts, ImportFact, RawDependency, Suppression,
    UsedRefs,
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
        for block in sfc::split(ext, source) {
            parse_block(
                allocator,
                &source[block.start..block.end],
                block.start as u32,
                block.source_type,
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
    visitor::collect_module_record(&ret.module_record, offset, builder);
    let can_skip_ast = !builder.opts.symbols
        && builder.opts.calls.is_empty()
        && ret.module_record.has_module_syntax
        && ret.module_record.dynamic_imports.is_empty()
        && ret.module_record.import_metas.is_empty()
        && memchr::memmem::find(text.as_bytes(), b"require").is_none()
        && (!ret.program.source_type.is_typescript()
            || memchr::memmem::find(text.as_bytes(), b"import(").is_none());
    if !can_skip_ast {
        visitor::collect_ast(&ret.program, offset, first, builder);
    }
    comments::collect(&ret.program, text, offset, builder);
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
    visitor::collect_module_record(&ret.module_record, offset, builder);
    visitor::collect_ast_stmts(&ret.program.body[..leading_stmts], offset, first, builder);
    comments::collect_within(&ret.program, &text[..cut], cut as u32, offset, builder);
}

pub(crate) fn shift(span: oxc_span::Span, offset: u32) -> Span {
    Span::new(span.start + offset, span.end + offset)
}
