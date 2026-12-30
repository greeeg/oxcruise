//! Lightweight byte-level scanner for `.css`, `.scss`, `.sass`, and `.less` stylesheets.
//!
//! Extracts `@import`, `@use`, `@forward`, `@plugin`, `@config`, `@reference`, and `url(...)`
//! references while skipping `/* ... */` and `// ...` comments, quoted string literals, and
//! external/data/fragment URLs.

use oxcruise_core::{DepKinds, ModuleSystem, Span};

use crate::facts::{FactsBuilder, SfcStyleLang, StylesheetContext};

pub(crate) fn extract(source: &str, b: &mut FactsBuilder<'_>) {
    extract_inner(source, 0, None, b);
}

pub(crate) fn extract_sfc_style(
    source: &str,
    offset: u32,
    lang: SfcStyleLang,
    b: &mut FactsBuilder<'_>,
) {
    extract_inner(source, offset, Some(lang), b);
}

fn map_ctx(sfc_lang: Option<SfcStyleLang>, ctx: StylesheetContext) -> StylesheetContext {
    match (sfc_lang, ctx) {
        (None, c) => c,
        (Some(lang), StylesheetContext::Default) => StylesheetContext::Sfc(lang),
        (Some(lang), StylesheetContext::Url) => StylesheetContext::SfcUrl(lang),
        (Some(lang), StylesheetContext::JsModule) => StylesheetContext::SfcJsModule(lang),
        (Some(_), c) => c,
    }
}

fn extract_inner(
    source: &str,
    offset: u32,
    sfc_lang: Option<SfcStyleLang>,
    b: &mut FactsBuilder<'_>,
) {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        // Block comment `/* ... */`
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // Line comment `// ...` (SCSS / Sass / Less)
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Skip CSS escape sequences (e.g. `\"` in `.foo\"`) so an escaped quote is not treated
        // as the start of a string literal.
        if bytes[i] == b'\\' && i + 1 < len && bytes[i + 1] != b'\n' {
            i += 2;
            continue;
        }
        // Skip standalone quoted strings so `//` or `/*` inside `content: "http://..."` is not
        // misread as a comment starter.
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            if let Some((_, _, _, next)) = read_quoted(source, i) {
                i = next;
                continue;
            }
            i += 1;
            continue;
        }
        // At-rules: `@import`, `@use`, `@forward`, `@plugin`, `@config`, `@reference`
        if bytes[i] == b'@' {
            let stmt_start = i as u32 + offset;
            let rest = &source[i + 1..];
            let matched = ["import", "use", "forward", "plugin", "config", "reference"]
                .iter()
                .find(|&&kw| {
                    rest.get(..kw.len())
                        .is_some_and(|s| s.eq_ignore_ascii_case(kw))
                        && rest.as_bytes().get(kw.len()).is_some_and(|c| {
                            c.is_ascii_whitespace()
                                || *c == b'"'
                                || *c == b'\''
                                || (kw.eq_ignore_ascii_case("import") && *c == b'(')
                        })
                });
            if let Some(&kw) = matched {
                i += 1 + kw.len();
                i = skip_ws(bytes, i);
                let is_import = kw.eq_ignore_ascii_case("import");
                let is_js_at_rule =
                    kw.eq_ignore_ascii_case("plugin") || kw.eq_ignore_ascii_case("config");
                // Less `@import (reference, optional) "./foo.less";`
                if is_import && bytes.get(i) == Some(&b'(') {
                    i = skip_balanced_parens(bytes, i);
                    i = skip_ws(bytes, i);
                }
                let mut extracted_any = false;
                loop {
                    if bytes
                        .get(i..i + 4)
                        .is_some_and(|s| s.eq_ignore_ascii_case(b"url("))
                    {
                        if let Some((spec, s, e, next)) = read_url_arg(source, i + 4) {
                            push_css_dep(
                                spec,
                                s + offset as usize,
                                e + offset as usize,
                                stmt_start,
                                DepKinds::IMPORT | DepKinds::URL,
                                map_ctx(sfc_lang, StylesheetContext::Url),
                                b,
                            );
                            i = next;
                            extracted_any = true;
                        } else {
                            break;
                        }
                    } else if let Some((spec, s, e, next)) = read_quoted(source, i) {
                        let ctx = if is_js_at_rule {
                            StylesheetContext::JsModule
                        } else {
                            StylesheetContext::Default
                        };
                        push_css_dep(
                            spec,
                            s + offset as usize,
                            e + offset as usize,
                            stmt_start,
                            DepKinds::IMPORT,
                            map_ctx(sfc_lang, ctx),
                            b,
                        );
                        i = next;
                        extracted_any = true;
                    } else {
                        break;
                    }
                    // Comma-separated Sass `@import "./a", "./b";`
                    if is_import {
                        let after = skip_ws(bytes, i);
                        if bytes.get(after) == Some(&b',') {
                            i = skip_ws(bytes, after + 1);
                            continue;
                        }
                    }
                    break;
                }
                if extracted_any {
                    continue;
                }
            }
            i += 1;
            continue;
        }
        // `url(...)`
        if (bytes[i] == b'u' || bytes[i] == b'U')
            && bytes
                .get(i..i + 4)
                .is_some_and(|s| s.eq_ignore_ascii_case(b"url("))
            && (i == 0 || !is_ident_byte(bytes[i - 1]))
        {
            let stmt_start = i as u32 + offset;
            if let Some((spec, s, e, next)) = read_url_arg(source, i + 4) {
                push_css_dep(
                    spec,
                    s + offset as usize,
                    e + offset as usize,
                    stmt_start,
                    DepKinds::URL,
                    map_ctx(sfc_lang, StylesheetContext::Url),
                    b,
                );
                i = next;
                continue;
            }
        }
        i += 1;
    }
}

fn skip_balanced_parens(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut depth = 0u32;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn read_quoted(source: &str, start: usize) -> Option<(&str, usize, usize, usize)> {
    let bytes = source.as_bytes();
    let quote = *bytes.get(start)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return Some((&source[start + 1..i], start + 1, i, i + 1));
        }
        i += 1;
    }
    None
}

fn read_url_arg(source: &str, open_end: usize) -> Option<(&str, usize, usize, usize)> {
    let bytes = source.as_bytes();
    let i = skip_ws(bytes, open_end);
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'"' || bytes[i] == b'\'' {
        let (spec, s, e, after_q) = read_quoted(source, i)?;
        let close = skip_ws(bytes, after_q);
        let next = if bytes.get(close) == Some(&b')') {
            close + 1
        } else {
            after_q
        };
        Some((spec, s, e, next))
    } else {
        let mut end = i;
        while end < bytes.len() && bytes[end] != b')' && !bytes[end].is_ascii_whitespace() {
            end += 1;
        }
        let close = skip_ws(bytes, end);
        if bytes.get(close) != Some(&b')') || end == i {
            return None;
        }
        Some((&source[i..end], i, end, close + 1))
    }
}

fn push_css_dep(
    raw: &str,
    start: usize,
    end: usize,
    stmt_start: u32,
    kind: DepKinds,
    ctx: StylesheetContext,
    b: &mut FactsBuilder<'_>,
) {
    let spec = raw.trim();
    if spec.is_empty()
        || spec.starts_with('#')
        || spec.starts_with("http://")
        || spec.starts_with("https://")
        || spec.starts_with("//")
        || spec.starts_with("data:")
        || spec.starts_with("blob:")
        || spec.starts_with("var(")
    {
        return;
    }
    // Strip query/hash suffix (`./font.woff2?v=1#iefix` -> `./font.woff2`) and leading `~` (Sass/webpack alias).
    let clean = spec
        .strip_prefix('~')
        .unwrap_or(spec)
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    if clean.is_empty() {
        return;
    }
    b.push_dep_with_context(
        clean,
        kind,
        ModuleSystem::Esm,
        Span::new(start as u32, end as u32),
        stmt_start,
        ctx,
    );
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use oxc_allocator::Allocator;

    use crate::{ExtractOptions, StylesheetContext, extract};

    #[test]
    fn extracts_css_and_scss_references_ignoring_comments_and_external_urls() {
        let src = r#"
/* @import "./commented.css"; */
// @use "./line-commented.scss";
@import "./reset.css";
@import url("tailwindcss");
@plugin "@tailwindcss/typography";
@use "./tokens" as t;
@forward "./mixins";
.hero {
  background: url("./bg.png?v=2");
  mask: url(data:image/svg+xml;base64,abc);
  icon: url("https://example.com/icon.svg");
  ref: url(#clip);
}
"#;
        let alloc = Allocator::default();
        let facts = extract(
            Path::new("src/app.scss"),
            src,
            &ExtractOptions::default(),
            &alloc,
        );
        let specs: Vec<&str> = facts.deps.iter().map(|d| d.specifier.as_str()).collect();
        assert_eq!(
            specs,
            vec![
                "./reset.css",
                "tailwindcss",
                "@tailwindcss/typography",
                "./tokens",
                "./mixins",
                "./bg.png",
            ]
        );
        let plugin = facts
            .deps
            .iter()
            .find(|d| d.specifier == "@tailwindcss/typography")
            .unwrap();
        assert_eq!(plugin.stylesheet_ctx, StylesheetContext::JsModule);
    }

    #[test]
    fn preserves_distinct_stylesheet_contexts_for_same_specifier() {
        let src = "@use './theme';\n@import url('./theme');\n@plugin './theme';\n";
        let alloc = Allocator::default();
        let facts = extract(
            Path::new("src/app.scss"),
            src,
            &ExtractOptions::default(),
            &alloc,
        );
        let ctxs: Vec<(&str, StylesheetContext)> = facts
            .deps
            .iter()
            .map(|d| (d.specifier.as_str(), d.stylesheet_ctx))
            .collect();
        assert_eq!(
            ctxs,
            vec![
                ("./theme", StylesheetContext::Default),
                ("./theme", StylesheetContext::Url),
                ("./theme", StylesheetContext::JsModule),
            ]
        );
    }

    #[test]
    fn extracts_tailwind_reference_comma_sass_imports_less_options_and_strings() {
        let src = r#"
@reference "./theme.css";
@import "./a.scss", "./b.scss", url("./c.css");
@import (reference, optional) "./mixins.less";
.a { content: "https://example.com"; } @import "./after-string.css";
.foo\" { color: red; } @import "./after-escaped-quote.css";
"#;
        let alloc = Allocator::default();
        let facts = extract(
            Path::new("src/app.scss"),
            src,
            &ExtractOptions::default(),
            &alloc,
        );
        let specs: Vec<&str> = facts.deps.iter().map(|d| d.specifier.as_str()).collect();
        assert_eq!(
            specs,
            vec![
                "./theme.css",
                "./a.scss",
                "./b.scss",
                "./c.css",
                "./mixins.less",
                "./after-string.css",
                "./after-escaped-quote.css",
            ]
        );
    }
}
