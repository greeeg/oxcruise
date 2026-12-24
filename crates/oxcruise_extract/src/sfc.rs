//! Splits single-file components (`.vue`, `.svelte`, `.astro`) into the script
//! blocks that oxc can parse. Offsets are byte positions in the original file so
//! dependency locations can be mapped back.

use oxc_span::SourceType;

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

pub(crate) struct SplitResult<'a> {
    pub blocks: Vec<Block>,
    pub external_scripts: Vec<ExternalScript<'a>>,
}

pub(crate) fn split<'a>(ext: &str, source: &'a str) -> SplitResult<'a> {
    let mut blocks = vec![];
    let mut external_scripts = vec![];
    let mut scan_from = 0;
    if ext == "astro"
        && let Some(b) = astro_frontmatter(source)
    {
        scan_from = b.end;
        blocks.push(b);
    }
    script_tags(source, scan_from, &mut blocks, &mut external_scripts);
    SplitResult {
        blocks,
        external_scripts,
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

fn script_tags<'a>(
    source: &'a str,
    from: usize,
    out: &mut Vec<Block>,
    external: &mut Vec<ExternalScript<'a>>,
) {
    let bytes = source.as_bytes();
    let mut pos = from;
    while let Some(tag_start) = find_ascii_ci(bytes, pos, b"<script") {
        let after_name = tag_start + "<script".len();
        // `<scripts>` or `<script-foo>` are not script tags.
        match bytes.get(after_name) {
            Some(b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/') => {}
            _ => {
                pos = after_name;
                continue;
            }
        }
        let Some(gt) = find_tag_end(source, after_name) else {
            break;
        };
        let attrs = &source[after_name..gt];
        let self_closing = attrs.trim_end().ends_with('/');
        let st = source_type_from_attrs(attrs);
        if st.is_some()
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

fn attr_with_span<'a>(attrs: &'a str, name: &str) -> Option<(&'a str, usize, usize)> {
    let bytes = attrs.as_bytes();
    let mut from = 0;
    while let Some(at) = find_ascii_ci(bytes, from, name.as_bytes()) {
        from = at + name.len();
        let boundary = at == 0 || bytes[at - 1].is_ascii_whitespace();
        let mut i = at + name.len();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if !boundary || bytes.get(i) != Some(&b'=') {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        return match bytes.get(i) {
            Some(&q @ (b'"' | b'\'')) => {
                let start = i + 1;
                let end = start + attrs[start..].find(q as char)?;
                Some((&attrs[start..end], start, end))
            }
            Some(_) => {
                let start = i;
                let mut end = start;
                while end < bytes.len() && !bytes[end].is_ascii_whitespace() && bytes[end] != b'>' {
                    end += 1;
                }
                // Strip trailing `/` from unquoted self-closing `<script src=./a.ts/>`.
                if end > start && bytes[end - 1] == b'/' && attrs[end..].trim().is_empty() {
                    end -= 1;
                }
                (end > start).then_some((&attrs[start..end], start, end))
            }
            None => None,
        };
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
}
