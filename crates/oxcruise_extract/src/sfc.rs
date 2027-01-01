//! Splits single-file components (`.vue`, `.svelte`, `.astro`) into the script
//! and style blocks that oxc and the stylesheet scanner can parse. Offsets are byte positions in
//! the original file so dependency locations can be mapped back.

use oxc_span::SourceType;

use crate::facts::SfcStyleLang;

pub(crate) struct Block {
    pub start: usize,
    pub end: usize,
    pub source_type: SourceType,
}

pub(crate) struct ExternalScript<'a> {
    pub src: &'a str,
    pub start: usize,
    pub end: usize,
    pub stmt_start: usize,
}

pub(crate) struct StyleBlock {
    pub start: usize,
    pub end: usize,
    pub lang: SfcStyleLang,
}

pub(crate) struct ExternalStyle<'a> {
    pub src: &'a str,
    pub start: usize,
    pub end: usize,
    pub stmt_start: usize,
    pub lang: SfcStyleLang,
}

pub(crate) struct SplitResult<'a> {
    pub blocks: Vec<Block>,
    pub external_scripts: Vec<ExternalScript<'a>>,
    pub style_blocks: Vec<StyleBlock>,
    pub external_styles: Vec<ExternalStyle<'a>>,
}

pub(crate) fn split<'a>(ext: &str, source: &'a str) -> SplitResult<'a> {
    let mut blocks = vec![];
    let mut external_scripts = vec![];
    let mut style_blocks = vec![];
    let mut external_styles = vec![];
    let mut scan_from = 0;
    if ext == "astro"
        && let Some(b) = astro_frontmatter(source)
    {
        scan_from = b.end;
        blocks.push(b);
    }
    scan_tags(
        ext,
        source,
        scan_from,
        &mut blocks,
        &mut external_scripts,
        &mut style_blocks,
        &mut external_styles,
    );
    SplitResult {
        blocks,
        external_scripts,
        style_blocks,
        external_styles,
    }
}

/// The `---` fenced frontmatter at the top of an Astro file (TypeScript).
fn astro_frontmatter(source: &str) -> Option<Block> {
    let trimmed = source.trim_start();
    let lead = source.len() - trimmed.len();
    let rest = trimmed.strip_prefix("---")?;
    let end_rel = rest.find("\n---")?;
    let start = lead + 3;
    Some(Block {
        start,
        end: start + end_rel,
        source_type: SourceType::ts(),
    })
}

fn find_ascii_ci(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    let first_lo = needle[0].to_ascii_lowercase();
    let first_hi = needle[0].to_ascii_uppercase();
    let mut i = from;
    while let Some(rel) = if first_lo == first_hi {
        memchr::memchr(first_lo, &haystack[i..])
    } else {
        memchr::memchr2(first_lo, first_hi, &haystack[i..])
    } {
        let pos = i + rel;
        if haystack
            .get(pos..pos + needle.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(needle))
        {
            return Some(pos);
        }
        i = pos + 1;
    }
    None
}

#[inline]
fn is_js_whitespace(ch: char) -> bool {
    ch.is_whitespace() || ch == '\u{FEFF}'
}

/// Skip a balanced Svelte `{ ... }` template expression starting at the opening `{`,
/// respecting strings, template literals, regex literals, and JS comments so `<script>` / `<style>`
/// inside expressions such as `{@html "<script>...</script>"}` or `{/\{/.test(x)}` are ignored.
fn skip_svelte_expr(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let len = bytes.len();
    // Recognize Svelte closing block tags (`{/if}`, `{/each}`, `{/await}`, `{/key}`, `{/snippet}`)
    // before entering regex scanning so `{/if}<style>...</style>` on the same line never treats
    // `/` as a regex delimiter or triggers repeated line scans.
    let mut close_k = start + 1;
    while close_k < len && bytes[close_k].is_ascii_whitespace() {
        close_k += 1;
    }
    if bytes.get(close_k) == Some(&b'/') {
        let mut k = close_k + 1;
        let ident_start = k;
        while k < len && (bytes[k].is_ascii_alphabetic() || bytes[k] == b'_') {
            k += 1;
        }
        if k > ident_start {
            while k < len && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if bytes.get(k) == Some(&b'}') {
                return k + 1;
            }
        }
    }

    let mut i = start + 1;
    let mut depth = 1u32;
    let mut quote: u8 = 0;
    let mut in_template = false;
    let mut tpl_depths: Vec<u32> = Vec::new();
    let mut prev_allows_regex = true;
    let mut after_dot = false;
    let mut no_regex_slash_until = 0usize;
    while i < len {
        let b = bytes[i];
        if quote != 0 {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        if in_template {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'`' {
                in_template = false;
                prev_allows_regex = false;
                after_dot = false;
                i += 1;
                continue;
            }
            if b == b'$' && bytes.get(i + 1) == Some(&b'{') {
                tpl_depths.push(depth);
                depth += 1;
                in_template = false;
                prev_allows_regex = true;
                after_dot = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        match b {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(len);
            }
            b'/' if prev_allows_regex => {
                after_dot = false;
                if i < no_regex_slash_until {
                    i += 1;
                    prev_allows_regex = true;
                    continue;
                }
                let mut j = i + 1;
                let mut in_class = false;
                let mut saw_slash = false;
                let mut closed = None;
                while j < len {
                    let rb = bytes[j];
                    if rb == b'\\' && j + 1 < len && bytes[j + 1] != b'\n' && bytes[j + 1] != b'\r'
                    {
                        if bytes[j + 1] == b'/' {
                            saw_slash = true;
                        }
                        j += 2;
                        continue;
                    }
                    if rb == b'\n' || rb == b'\r' {
                        break;
                    }
                    if in_class {
                        if rb == b'/' {
                            saw_slash = true;
                        } else if rb == b']' {
                            in_class = false;
                        }
                        j += 1;
                        continue;
                    }
                    if rb == b'[' {
                        in_class = true;
                        j += 1;
                        continue;
                    }
                    if rb == b'/' {
                        closed = Some(j + 1);
                        break;
                    }
                    j += 1;
                }
                if let Some(end) = closed {
                    i = end;
                    prev_allows_regex = false;
                } else {
                    if !saw_slash {
                        no_regex_slash_until = j;
                    }
                    i += 1;
                    prev_allows_regex = true;
                }
            }
            b'/' => {
                i += 1;
                prev_allows_regex = true;
                after_dot = false;
            }
            b'\'' | b'"' => {
                quote = b;
                prev_allows_regex = false;
                after_dot = false;
                i += 1;
            }
            b'`' => {
                in_template = true;
                prev_allows_regex = false;
                after_dot = false;
                i += 1;
            }
            b'{' => {
                depth += 1;
                prev_allows_regex = true;
                after_dot = false;
                i += 1;
            }
            b'}' => {
                after_dot = false;
                if let Some(&saved) = tpl_depths.last()
                    && depth == saved + 1
                {
                    tpl_depths.pop();
                    depth = saved;
                    in_template = true;
                    prev_allows_regex = false;
                    i += 1;
                    continue;
                }
                depth -= 1;
                prev_allows_regex = false;
                i += 1;
                if depth == 0 {
                    return i;
                }
            }
            b if b.is_ascii_whitespace() => {
                i += 1;
            }
            b'.' => {
                if bytes.get(i..i + 3) == Some(b"...") {
                    i += 3;
                    after_dot = false;
                } else {
                    i += 1;
                    after_dot = true;
                }
                prev_allows_regex = true;
            }
            b'#' if after_dot => {
                // JS private field member access (`obj.#in / 2`).
                i += 1;
                while i < len {
                    let nb = bytes[i];
                    if nb.is_ascii_alphanumeric() || nb == b'_' || nb == b'$' {
                        i += 1;
                    } else if nb >= 0x80 {
                        let Some(nch) = source[i..].chars().next() else {
                            break;
                        };
                        if is_js_whitespace(nch) {
                            break;
                        }
                        i += nch.len_utf8();
                    } else {
                        break;
                    }
                }
                prev_allows_regex = false;
                after_dot = false;
            }
            b'#' | b'@' if !after_dot && bytes.get(i + 1).is_some_and(u8::is_ascii_alphabetic) => {
                i += 1;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                prev_allows_regex = true;
                after_dot = false;
            }
            b if b.is_ascii_alphabetic() || b == b'_' || b == b'$' => {
                let ident_start = i;
                i += 1;
                while i < len {
                    let nb = bytes[i];
                    if nb.is_ascii_alphanumeric() || nb == b'_' || nb == b'$' {
                        i += 1;
                    } else if nb >= 0x80 {
                        let Some(nch) = source[i..].chars().next() else {
                            break;
                        };
                        if is_js_whitespace(nch) {
                            break;
                        }
                        i += nch.len_utf8();
                    } else {
                        break;
                    }
                }
                prev_allows_regex = !after_dot
                    && matches!(
                        &bytes[ident_start..i],
                        b"return"
                            | b"case"
                            | b"throw"
                            | b"in"
                            | b"instanceof"
                            | b"typeof"
                            | b"void"
                            | b"delete"
                            | b"new"
                            | b"of"
                            | b"await"
                            | b"yield"
                            | b"else"
                            | b"if"
                    );
                after_dot = false;
            }
            b if b >= 0x80 => {
                let Some(ch) = source[i..].chars().next() else {
                    break;
                };
                i += ch.len_utf8();
                if !is_js_whitespace(ch) {
                    while i < len {
                        let nb = bytes[i];
                        if nb.is_ascii_alphanumeric() || nb == b'_' || nb == b'$' {
                            i += 1;
                        } else if nb >= 0x80 {
                            let Some(nch) = source[i..].chars().next() else {
                                break;
                            };
                            if is_js_whitespace(nch) {
                                break;
                            }
                            i += nch.len_utf8();
                        } else {
                            break;
                        }
                    }
                    prev_allows_regex = false;
                    after_dot = false;
                }
            }
            b if b.is_ascii_digit() => {
                i += 1;
                while i < len
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
                {
                    i += 1;
                }
                prev_allows_regex = false;
                after_dot = false;
            }
            b'+' | b'-' if bytes.get(i + 1) == Some(&b) => {
                i += 2;
                after_dot = false;
            }
            b')' | b']' => {
                prev_allows_regex = false;
                after_dot = false;
                i += 1;
            }
            _ => {
                prev_allows_regex = true;
                after_dot = false;
                i += 1;
            }
        }
    }
    len
}

fn style_lang_from_attrs(attrs: &str) -> SfcStyleLang {
    match attr(attrs, "lang").map(str::to_ascii_lowercase).as_deref() {
        Some("scss" | "sass") => SfcStyleLang::Sass,
        Some("less") => SfcStyleLang::Less,
        _ => SfcStyleLang::Css,
    }
}

fn scan_tags<'a>(
    ext: &str,
    source: &'a str,
    from: usize,
    out: &mut Vec<Block>,
    external: &mut Vec<ExternalScript<'a>>,
    style_blocks: &mut Vec<StyleBlock>,
    external_styles: &mut Vec<ExternalStyle<'a>>,
) {
    let bytes = source.as_bytes();
    let is_svelte = ext == "svelte";
    let mut pos = from;
    while pos < bytes.len() {
        let next_pos = if is_svelte {
            memchr::memchr2(b'<', b'{', &bytes[pos..]).map(|r| pos + r)
        } else {
            memchr::memchr(b'<', &bytes[pos..]).map(|r| pos + r)
        };
        let Some(tag_start) = next_pos else {
            break;
        };
        if is_svelte && bytes[tag_start] == b'{' {
            pos = skip_svelte_expr(source, tag_start);
            continue;
        }
        // Skip HTML comments (`<!-- ... -->`) so commented-out tags are ignored.
        if bytes.get(tag_start..tag_start + 4) == Some(b"<!--") {
            match find_ascii_ci(bytes, tag_start + 4, b"-->") {
                Some(end) => {
                    pos = end + 3;
                    continue;
                }
                None => break,
            }
        }
        let is_script = bytes
            .get(tag_start..tag_start + "<script".len())
            .is_some_and(|s| s.eq_ignore_ascii_case(b"<script"))
            && matches!(
                bytes.get(tag_start + "<script".len()),
                Some(b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/')
            );
        let is_style = !is_script
            && bytes
                .get(tag_start..tag_start + "<style".len())
                .is_some_and(|s| s.eq_ignore_ascii_case(b"<style"))
            && matches!(
                bytes.get(tag_start + "<style".len()),
                Some(b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/')
            );
        if !is_script && !is_style {
            // Skip over non-script/style start tags (including quoted attribute values) so `<!--`
            // or `<script` inside an attribute like `<div title="<!--">` is not misread.
            if bytes
                .get(tag_start + 1)
                .is_some_and(u8::is_ascii_alphabetic)
                && let Some(gt) = find_tag_end(source, tag_start + 1)
            {
                pos = gt + 1;
            } else {
                pos = tag_start + 1;
            }
            continue;
        }
        let name_len = if is_script {
            "<script".len()
        } else {
            "<style".len()
        };
        let after_name = tag_start + name_len;
        let Some(gt) = find_tag_end(source, after_name) else {
            break;
        };
        let attrs = &source[after_name..gt];
        let self_closing = attrs.trim_end().ends_with('/');
        let is_astro_inline = ext == "astro" && has_attr(attrs, "is:inline");
        if is_script {
            let st = source_type_from_attrs(attrs);
            // Astro `<script is:inline src="...">` emits a raw runtime `<script>` tag that bypasses
            // module bundling (e.g. files served from `public/`).
            if st.is_some()
                && !is_astro_inline
                && let Some((raw_src, rel_start, _rel_end)) = attr_with_span(attrs, "src")
                && let Some((src, trim_start, trim_end)) = clean_script_src(raw_src)
            {
                external.push(ExternalScript {
                    src,
                    start: after_name + rel_start + trim_start,
                    end: after_name + rel_start + trim_end,
                    stmt_start: tag_start,
                });
            }
            let body_start = gt + 1;
            if self_closing {
                pos = body_start;
                continue;
            }
            let Some(body_end) = find_ascii_ci(bytes, body_start, b"</script") else {
                break;
            };
            pos = body_end;
            if let Some(st) = st
                && !source[body_start..body_end].trim().is_empty()
            {
                out.push(Block {
                    start: body_start,
                    end: body_end,
                    source_type: st,
                });
            }
        } else {
            let lang = style_lang_from_attrs(attrs);
            if !is_astro_inline
                && let Some((raw_src, rel_start, _rel_end)) = attr_with_span(attrs, "src")
                && let Some((src, trim_start, trim_end)) = clean_script_src(raw_src)
            {
                external_styles.push(ExternalStyle {
                    src,
                    start: after_name + rel_start + trim_start,
                    end: after_name + rel_start + trim_end,
                    stmt_start: tag_start,
                    lang,
                });
            }
            let body_start = gt + 1;
            if self_closing {
                pos = body_start;
                continue;
            }
            let Some(body_end) = find_ascii_ci(bytes, body_start, b"</style") else {
                break;
            };
            pos = body_end;
            if !is_astro_inline && !source[body_start..body_end].trim().is_empty() {
                style_blocks.push(StyleBlock {
                    start: body_start,
                    end: body_end,
                    lang,
                });
            }
        }
    }
}

fn clean_script_src(raw: &str) -> Option<(&str, usize, usize)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with('{')
        || trimmed.starts_with("//")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("data:")
        || trimmed.starts_with("blob:")
    {
        return None;
    }
    let start = raw.len() - raw.trim_start().len();
    let end = start + trimmed.len();
    Some((trimmed, start, end))
}

/// Index of the `>` that closes the tag opening at `from`, skipping quoted attribute values.
fn find_tag_end(source: &str, from: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, &b) in source.as_bytes().iter().enumerate().skip(from) {
        match (quote, b) {
            (None, b'"' | b'\'') => quote = Some(b),
            (Some(q), _) if q == b => quote = None,
            (None, b'>') => return Some(i),
            _ => {}
        }
    }
    None
}

fn source_type_from_attrs(attrs: &str) -> Option<SourceType> {
    let lang = attr(attrs, "lang").or_else(|| attr(attrs, "type"));
    let ty = attr(attrs, "type");
    // `<script type="application/json">`, `text/template`, ... are not code.
    if let Some(t) = ty {
        let t = t.to_ascii_lowercase();
        if !(t.is_empty() || t.contains("javascript") || t.contains("typescript") || t == "module")
        {
            return None;
        }
    }
    Some(match lang.map(str::to_ascii_lowercase).as_deref() {
        Some("ts" | "typescript") => SourceType::ts(),
        Some("tsx") => SourceType::tsx(),
        Some("jsx") => SourceType::jsx(),
        _ => SourceType::mjs(),
    })
}

fn attr<'a>(attrs: &'a str, name: &str) -> Option<&'a str> {
    attr_with_span(attrs, name).map(|(v, _, _)| v)
}

fn has_attr(attrs: &str, name: &str) -> bool {
    scan_attrs(attrs, name, true).is_some()
}

fn attr_with_span<'a>(attrs: &'a str, name: &str) -> Option<(&'a str, usize, usize)> {
    scan_attrs(attrs, name, false).and_then(|v| v)
}

/// Scan HTML tag attributes while skipping quoted values so text inside another attribute's value
/// never matches as an attribute name.
///
/// Returns `Some(Some((value, start, end)))` when `name` has a value, `Some(None)` when `name` is
/// a boolean attribute (only returned when `allow_boolean` is true), or `None` when absent.
fn scan_attrs<'a>(
    attrs: &'a str,
    target: &str,
    allow_boolean: bool,
) -> Option<Option<(&'a str, usize, usize)>> {
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        // Skip whitespace and stray `/` (e.g. trailing self-closing slash).
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        // Read attribute name.
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'/' | b'>' | b'"' | b'\'')
        {
            i += 1;
        }
        let attr_name = &attrs[name_start..i];
        let matched = !attr_name.is_empty() && attr_name.eq_ignore_ascii_case(target);

        // Skip whitespace before optional `=`.
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            if matched && allow_boolean {
                return Some(None);
            }
            // If we got stuck on a stray quote/char, advance by one byte.
            if i == name_start {
                i += 1;
            }
            continue;
        }
        i += 1; // skip `=`
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let val = match bytes.get(i) {
            Some(&q @ (b'"' | b'\'')) => {
                let start = i + 1;
                let rel_end = attrs[start..].find(q as char)?;
                let end = start + rel_end;
                i = end + 1;
                Some((&attrs[start..end], start, end))
            }
            Some(_) => {
                let start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                let mut end = i;
                // Strip trailing `/` from unquoted self-closing `<script src=./a.ts/>`.
                if end > start && bytes[end - 1] == b'/' && attrs[end..].trim().is_empty() {
                    end -= 1;
                }
                (end > start).then_some((&attrs[start..end], start, end))
            }
            None => None,
        };
        if matched {
            if let Some(v) = val {
                return Some(Some(v));
            }
            if allow_boolean {
                return Some(None);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use oxc_allocator::Allocator;

    use crate::{ExtractOptions, extract};

    #[test]
    fn extracts_script_src_references_across_sfcs() {
        let alloc = Allocator::default();
        let astro = r#"---
import Layout from '../layouts/Base.astro';
---
<script src="../scripts/init.ts"></script>
<script src='../scripts/self-closing.ts' />
<script src=../scripts/unquoted.js></script>
<script src="https://cdn.example.com/app.js"></script>
<script src="//cdn.example.com/proto.js"></script>
<script type="application/json" src="./data.json"></script>
<script src={dynamicUrl}></script>
"#;
        let f = extract(
            Path::new("src/pages/index.astro"),
            astro,
            &ExtractOptions::default(),
            &alloc,
        );
        let specs: Vec<&str> = f.deps.iter().map(|d| d.specifier.as_str()).collect();
        assert_eq!(
            specs,
            vec![
                "../layouts/Base.astro",
                "../scripts/init.ts",
                "../scripts/self-closing.ts",
                "../scripts/unquoted.js",
            ]
        );

        let vue = "<script lang=\"ts\" src=\"./Comp.ts\"></script>\n<template><div/></template>\n";
        let fv = extract(
            Path::new("src/Comp.vue"),
            vue,
            &ExtractOptions::default(),
            &alloc,
        );
        assert_eq!(
            fv.deps
                .iter()
                .map(|d| d.specifier.as_str())
                .collect::<Vec<_>>(),
            vec!["./Comp.ts"]
        );

        let svelte = "<script src=\"./helper.ts\" />\n<p>hi</p>\n";
        let fs = extract(
            Path::new("src/Widget.svelte"),
            svelte,
            &ExtractOptions::default(),
            &alloc,
        );
        assert_eq!(
            fs.deps
                .iter()
                .map(|d| d.specifier.as_str())
                .collect::<Vec<_>>(),
            vec!["./helper.ts"]
        );
    }

    #[test]
    fn handles_html_comments_quoted_attr_values_astro_inline_and_vue_default_export() {
        let alloc = Allocator::default();
        let astro = r#"---
import Base from '../layouts/Base.astro';
---
<!-- <script src="./commented-out.ts"></script> -->
<script is:inline src="/analytics.js"></script>
<script data-note=" src='./decoy.ts'" src="./real.ts"></script>
"#;
        let fa = extract(
            Path::new("src/pages/index.astro"),
            astro,
            &ExtractOptions {
                symbols: true,
                ..Default::default()
            },
            &alloc,
        );
        let specs: Vec<&str> = fa.deps.iter().map(|d| d.specifier.as_str()).collect();
        assert_eq!(specs, vec!["../layouts/Base.astro", "./real.ts"]);
        // Astro external scripts are side-effect scripts (no synthetic default import).
        assert!(!fa.imports.iter().any(|i| i.specifier == "./real.ts"));

        // Vue external `<script src="./Comp.ts">` credits Comp.ts's default export.
        let vue = "<script data-note=\"src='./wrong.ts'\" lang=\"ts\" src=\"./Comp.ts\"></script>\n<template><div/></template>\n";
        let fv = extract(
            Path::new("src/Comp.vue"),
            vue,
            &ExtractOptions {
                symbols: true,
                ..Default::default()
            },
            &alloc,
        );
        assert_eq!(
            fv.deps
                .iter()
                .map(|d| d.specifier.as_str())
                .collect::<Vec<_>>(),
            vec!["./Comp.ts"]
        );
        assert!(
            fv.imports
                .iter()
                .any(|i| i.specifier == "./Comp.ts" && i.imported == "default"),
            "expected Vue external script to import default export: {:?}",
            fv.imports
        );

        // `<!--` and `<script` inside quoted attribute values on non-script tags must not swallow
        // or spoof real script tags, while real HTML comments remain excluded.
        let vue_attr_comment = r#"<template>
  <div title="<!--"></div>
  <span data-x='<script>import "./decoy.ts";</script>'></span>
  <!-- <script>import "./commented.ts";</script> -->
</template>
<script>import "./used.ts";</script>
"#;
        let f_attr = extract(
            Path::new("src/AttrComment.vue"),
            vue_attr_comment,
            &ExtractOptions::default(),
            &alloc,
        );
        let attr_specs: Vec<&str> = f_attr.deps.iter().map(|d| d.specifier.as_str()).collect();
        assert_eq!(attr_specs, vec!["./used.ts"]);
    }

    #[test]
    fn extracts_sfc_style_blocks_and_skips_svelte_template_expressions() {
        let alloc = Allocator::default();
        let astro = r#"---
import Base from "../layouts/Base.astro";
---
<style lang="scss">
@use "../styles/tokens";
</style>
<style is:inline>
@import "../styles/inline-ignored.css";
</style>
<style src="../styles/ext.css"></style>
"#;
        let fa = extract(
            Path::new("src/pages/index.astro"),
            astro,
            &ExtractOptions::default(),
            &alloc,
        );
        let specs: Vec<&str> = fa.deps.iter().map(|d| d.specifier.as_str()).collect();
        assert_eq!(
            specs,
            vec![
                "../layouts/Base.astro",
                "../styles/tokens",
                "../styles/ext.css"
            ]
        );

        let svelte = r#"<script lang="ts">
import { real } from "./real";
</script>
<p>{/\{/.test(value)}</p>
<p>{value.replace(/[{}]/g, "")}</p>
<p>{a / b + c / d}</p>
{#if /\{/.test(value)}<span>ok</span>{/if}
{@html `<script>import "./fake-script";</script><style>@import "./fake-style.css";</style>`}
<style>
@import "./real-style.css";
</style>
"#;
        let fs = extract(
            Path::new("src/Widget.svelte"),
            svelte,
            &ExtractOptions::default(),
            &alloc,
        );
        let s_specs: Vec<&str> = fs.deps.iter().map(|d| d.specifier.as_str()).collect();
        assert_eq!(s_specs, vec!["./real", "./real-style.css"]);

        // Svelte closing block tags, keyword property names, and Unicode identifiers followed on
        // the same line by `<style>` or `<script>` must not trigger regex scanning.
        for case in [
            r#"{#if ok}x{/if}<style>@import "./theme.css";</style>"#,
            r#"{obj.in / 2}<style>@import "./theme.css";</style>"#,
            r#"{obj?.new / 2}<style>@import "./theme.css";</style>"#,
            r#"{obj.#in / 2}<style>@import "./theme.css";</style>"#,
            r#"{π / 2}<style>@import "./theme.css";</style>"#,
            r#"{ifπ / 2}<style>@import "./theme.css";</style>"#,
            r#"{/if/.test(x)}<style>@import "./theme.css";</style>"#,
            "{typeof\u{FEFF}/\\{/.test(x)}<style>@import \"./theme.css\";</style>",
        ] {
            let f = extract(
                Path::new("src/Edge.svelte"),
                case,
                &ExtractOptions::default(),
                &alloc,
            );
            let specs: Vec<&str> = f.deps.iter().map(|d| d.specifier.as_str()).collect();
            assert_eq!(specs, vec!["./theme.css"], "failed on svelte case: {case}");
        }
    }
}
